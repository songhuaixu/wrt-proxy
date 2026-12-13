use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use signal_hook::{SigId, consts::signal, flag, low_level};

use super::actions::{self, Access, ActionId, Denied};
use super::cards::{self, Action, Audience, Cards, Click, View, Visitor};
use super::commands::{Answer, Commands, ResultMessage, Task};
use super::delivery::{self, Attempt, Destination, Outbox, Outcome, Plan};
use super::scores;
use super::socket::Socket;
use super::status::{Monitor, Query};
use super::{BotConfig, CERTS, ONLINE, binding, history, private_file, replace, webhook};
use crate::core::services::VpnAction;

const HEARTBEAT: Duration = Duration::from_secs(30);
const ACK_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const CARD_RECEIPT: &str = "var/run/wrt-proxy-wecom.card-receipt";

pub(super) fn run(root: &Path, config: &BotConfig, stop: &Stop, status: Monitor<'_>) {
    let online = Online(root.join(ONLINE));
    online.clear();
    let mut bot = Bot {
        root,
        config,
        status,
        serial: 0,
        seen: VecDeque::new(),
        write_seen: VecDeque::new(),
        commands: Commands::default(),
        job: None,
        cards: Cards::new().ok(),
        card_job: None,
        scores: scores::Scores::default(),
        stopping: Arc::clone(&stop.flag),
        outbox: Outbox::new(),
        alert_plan: Plan::new(config, delivery::mode(root, config)),
        wire_receipts: Vec::new(),
        webhook_jobs: Vec::new(),
    };
    let mut backoff = Duration::from_secs(2);
    while !stop.requested() {
        bot.status.sample();
        let mut authenticated = false;
        let result = Socket::connect(&root.join(CERTS), &stop.flag)
            .and_then(|mut socket| bot.connected(&mut socket, &online, &mut authenticated, stop));
        online.clear();
        bot.disconnect_outbox();
        if stop.requested() {
            break;
        }
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
        {
            eprintln!("企微连接被另一个实例接管。重启本服务可重新连接。");
            while !stop.requested() {
                bot.status.sample();
                let _ = bot.pump_outbox(None);
                std::thread::sleep(Duration::from_secs(1));
            }
            break;
        }
        if authenticated {
            backoff = Duration::from_secs(2);
        }
        let delay = if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        {
            eprintln!("企微认证未通过，请核对机器人配置。");
            MAX_BACKOFF
        } else {
            backoff
        };
        let next = Instant::now() + delay;
        while !stop.requested() && Instant::now() < next {
            bot.status.sample();
            let _ = bot.pump_outbox(None);
            std::thread::sleep(
                next.saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(1)),
            );
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
    if let Some(job) = bot.job {
        let _ = job.worker.join();
    }
    if let Some(job) = bot.card_job {
        let _ = job.worker.join();
    }
    bot.scores.join();
    for job in bot.webhook_jobs {
        let _ = job.worker.join();
    }
}

struct Job {
    request: String,
    stream: String,
    owner: String,
    vpn: bool,
    worker: JoinHandle<Result<ResultMessage, String>>,
}

struct CardJob {
    visitor: Visitor,
    worker: JoinHandle<Result<View, String>>,
}

struct WebhookJob {
    token: u64,
    worker: JoinHandle<bool>,
}

struct Receipt {
    token: u64,
    request: String,
    deadline: Instant,
    card: bool,
}

struct Bot<'a, 'root> {
    root: &'a Path,
    config: &'a BotConfig,
    status: Monitor<'root>,
    serial: u64,
    seen: VecDeque<String>,
    write_seen: VecDeque<String>,
    commands: Commands,
    job: Option<Job>,
    cards: Option<Cards>,
    card_job: Option<CardJob>,
    scores: scores::Scores,
    stopping: Arc<AtomicBool>,
    outbox: Outbox,
    alert_plan: Plan,
    wire_receipts: Vec<Receipt>,
    webhook_jobs: Vec<WebhookJob>,
}

impl Bot<'_, '_> {
    fn access(&self, visitor: &Visitor) -> Access {
        Access::new(self.root, self.config, &visitor.user, visitor.in_group())
    }

    fn busy(&self) -> bool {
        self.job.is_some() || self.card_job.is_some()
    }

    fn id(&mut self, command: &str) -> String {
        self.serial = self.serial.wrapping_add(1);
        format!("{command}-{}-{}", std::process::id(), self.serial)
    }

    fn connected(
        &mut self,
        socket: &mut Socket<'_>,
        online: &Online,
        authenticated: &mut bool,
        stop: &Stop,
    ) -> io::Result<()> {
        let auth = json!({ "bot_id": self.config.bot_id, "secret": self.config.secret });
        if !self.request(socket, "aibot_subscribe", Some(auth), false)? {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        *authenticated = true;
        online.set();
        let mut heartbeat = Instant::now() + HEARTBEAT;
        while !stop.requested() {
            self.status.sample();
            self.finish_job(socket)?;
            self.finish_card_job(socket)?;
            if let Some((visitor, view)) = self.scores.finish()
                && self.may_deliver(&visitor)
            {
                self.deliver_card(socket, None, &visitor, view)?;
            }
            if Instant::now() >= heartbeat {
                if !self.request(socket, "ping", None, true)? {
                    return Err(io::Error::from(io::ErrorKind::ConnectionReset));
                }
                heartbeat = Instant::now() + HEARTBEAT;
            }
            self.pump_outbox(Some(socket))?;
            let mut deadline = heartbeat
                .min(self.status.deadline())
                .min(Instant::now() + Duration::from_secs(2));
            if self.busy() || !self.webhook_jobs.is_empty() {
                deadline = deadline.min(Instant::now() + Duration::from_millis(100));
            }
            if let Some(message) = receive(socket, deadline)? {
                self.incoming(socket, &message)?;
            }
        }
        Ok(())
    }

    fn pump_outbox(&mut self, mut socket: Option<&mut Socket<'_>>) -> io::Result<()> {
        self.finish_deliveries();
        let root = self.root;
        self.outbox.discard_waiting(|notification| {
            notification.outage.is_some()
                && delivery::muted_until(root, notification.service).is_some()
        });
        let connected = socket.is_some();
        if connected
            && self.outbox.has_room()
            && let Some(test) = delivery::take_test(self.root)
        {
            let at = Instant::now();
            self.outbox.enqueue(
                test,
                &self.alert_plan.sample_routes,
                Some(at + Duration::from_secs(30)),
                at,
            );
        }
        while self.outbox.has_room()
            && (connected || self.alert_plan.can_send_offline())
            && let Some(notification) = self.status.next_delivery()
        {
            self.status.delivered(&notification);
            self.outbox
                .enqueue(notification, &self.alert_plan.routes, None, Instant::now());
        }
        while let Some(attempt) = self.outbox.next(
            |destination| connected || matches!(destination, Destination::Webhook(_)),
            Instant::now(),
        ) {
            match &attempt.destination {
                Destination::Webhook(url) => self.send_webhook(url.clone(), attempt),
                Destination::Bot { .. } => {
                    let socket = socket.as_deref_mut().expect("a connected bot destination");
                    self.send_alert(socket, attempt)?;
                }
            }
        }
        Ok(())
    }

    fn send_alert(&mut self, socket: &mut Socket<'_>, attempt: Attempt) -> io::Result<()> {
        let Destination::Bot {
            chat_id,
            group,
            card,
        } = attempt.destination
        else {
            return Ok(());
        };
        let notification = attempt.notification;
        let name = super::device_name(self.root);
        let body = if card {
            let Some(cards) = &mut self.cards else {
                self.outbox
                    .settle(attempt.token, Outcome::Rejected, Instant::now());
                record_card(self.root, Outcome::Rejected);
                return Ok(());
            };
            let (audience, access) = if group {
                (
                    Audience::Group(chat_id.clone()),
                    Access::anyone(self.root, self.config, true),
                )
            } else {
                let visitor = Visitor::private(chat_id.clone());
                let access = Access::new(self.root, self.config, &visitor.user, false);
                (Audience::Person(visitor), access)
            };
            let view = match notification.outage {
                Some((incident, true)) => {
                    Action::incident_alert(&name, incident, &notification.text)
                }
                None if notification.reference.starts_with("switch-") => {
                    Action::switch_notice(&notification.text)
                }
                _ => Action::alert_view(
                    &name,
                    notification.service,
                    &notification.text,
                    &notification.event_number(),
                ),
            };
            let template = cards.issue(view.permit(&access), audience);
            json!({"msgtype": "template_card", "template_card": template})
        } else {
            json!({"msgtype": "markdown", "markdown": {"content": notification.text}})
        };
        let request = self.id("alert");
        self.wire_receipts.push(Receipt {
            token: attempt.token,
            request: request.clone(),
            deadline: Instant::now() + ACK_TIMEOUT,
            card,
        });
        send_chat(socket, &request, &chat_id, body)
    }

    fn send_webhook(&mut self, url: String, attempt: Attempt) {
        let root = self.root.to_path_buf();
        let token = attempt.token;
        let notification = attempt.notification;
        let text = if attempt.using_backup {
            format!(
                "{}\n事件编号 {}\n在企微智能机器人发「菜单」查看告警与历史。",
                notification.text,
                notification.event_number()
            )
        } else {
            notification.text
        };
        match thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || webhook::send(&root, &url, &text).is_ok())
        {
            Ok(worker) => self.webhook_jobs.push(WebhookJob { token, worker }),
            Err(_) => self.outbox.settle(token, Outcome::Rejected, Instant::now()),
        }
    }

    fn finish_deliveries(&mut self) {
        let now = Instant::now();
        while let Some(index) = self
            .webhook_jobs
            .iter()
            .position(|job| job.worker.is_finished())
        {
            let job = self.webhook_jobs.swap_remove(index);
            let outcome = if job.worker.join().unwrap_or(false) {
                Outcome::Accepted
            } else {
                Outcome::Rejected
            };
            self.outbox.settle(job.token, outcome, now);
        }
        while let Some(index) = self
            .wire_receipts
            .iter()
            .position(|receipt| receipt.deadline <= now)
        {
            let receipt = self.wire_receipts.swap_remove(index);
            self.resolve_receipt(receipt, Outcome::Unknown);
        }
    }

    fn disconnect_outbox(&mut self) {
        while let Some(receipt) = self.wire_receipts.pop() {
            self.resolve_receipt(receipt, Outcome::Unknown);
        }
    }

    fn resolve_receipt(&mut self, receipt: Receipt, outcome: Outcome) {
        if receipt.card {
            record_card(self.root, outcome);
        }
        self.outbox.settle(receipt.token, outcome, Instant::now());
    }

    fn receive_receipt(&mut self, frame: &Value) -> bool {
        if matches!(
            frame["cmd"].as_str(),
            Some("aibot_msg_callback" | "aibot_event_callback")
        ) || frame["errcode"].as_i64().is_none()
        {
            return false;
        }
        let Some(request) = frame["headers"]["req_id"].as_str() else {
            return false;
        };
        let Some(index) = self
            .wire_receipts
            .iter()
            .position(|receipt| receipt.request == request)
        else {
            return false;
        };
        let receipt = self.wire_receipts.swap_remove(index);
        let outcome = if frame["errcode"].as_i64() == Some(0) {
            Outcome::Accepted
        } else {
            Outcome::Rejected
        };
        self.resolve_receipt(receipt, outcome);
        true
    }

    fn request(
        &mut self,
        socket: &mut Socket<'_>,
        command: &str,
        body: Option<Value>,
        ready: bool,
    ) -> io::Result<bool> {
        let id = self.id(command);
        let mut frame = json!({"cmd": command, "headers": {"req_id": id}});
        if let Some(body) = body {
            frame["body"] = body;
        }
        send(socket, &frame)?;
        let deadline = Instant::now() + ACK_TIMEOUT;
        while let Some(response) = receive(socket, deadline)? {
            if response["headers"]["req_id"].as_str() == Some(id.as_str())
                && let Some(code) = response["errcode"].as_i64()
                && !matches!(
                    response["cmd"].as_str(),
                    Some("aibot_msg_callback" | "aibot_event_callback")
                )
            {
                return Ok(code == 0);
            }
            if ready {
                self.incoming(socket, &response)?;
            }
        }
        Err(io::Error::from(io::ErrorKind::TimedOut))
    }

    fn incoming(&mut self, socket: &mut Socket<'_>, frame: &Value) -> io::Result<()> {
        if self.receive_receipt(frame) {
            return Ok(());
        }
        if frame["cmd"] == "aibot_event_callback"
            && frame["body"]["event"]["eventtype"] == "disconnected_event"
        {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        if frame["cmd"] == "aibot_event_callback" {
            return self.card_event(socket, frame);
        }
        if self.card_message(socket, frame)? {
            return Ok(());
        }
        let Some((request_id, message_id, owner, answer)) = self.reply(frame) else {
            return Ok(());
        };
        let stream = self.id("stream");
        match answer {
            Answer::Text(content) => respond(socket, request_id, &stream, &content, true)?,
            Answer::Work(_) if self.busy() => {
                let content = if self.job.as_ref().is_some_and(|job| job.vpn) {
                    "已有内网 VPN 操作正在执行。"
                } else {
                    "已有操作正在执行，请稍后重试。"
                };
                respond(socket, request_id, &stream, content, true)?;
            }
            Answer::Work(task) => {
                let vpn = task.is_vpn();
                let changes_state = task.changes_state();
                let content = if vpn {
                    "正在处理内网 VPN 操作…"
                } else {
                    "正在处理，请稍候…"
                };
                respond(socket, request_id, &stream, content, false)?;
                let root = self.root.to_path_buf();
                let actor = owner.to_owned();
                match thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let audit = task.audit().map(|(title, target)| {
                            history::Operation::start(
                                &root,
                                &actor,
                                "企微文字",
                                title,
                                "文字操作",
                                &target,
                            )
                        });
                        let mut result = task.run(&root);
                        if let Some(audit) = audit
                            && !audit.finish(&root, &result)
                            && let Ok(result) = &mut result
                        {
                            result
                                .text
                                .push_str("\n操作历史未完整写入，请查看企微自检。");
                        }
                        result
                    }) {
                    Ok(worker) => {
                        if changes_state {
                            remember(&mut self.write_seen, message_id);
                        }
                        self.job = Some(Job {
                            request: request_id.into(),
                            stream,
                            owner: owner.into(),
                            vpn,
                            worker,
                        });
                    }
                    Err(_) => respond(socket, request_id, &stream, "无法启动操作，请重试。", true)?,
                }
            }
        }
        remember(&mut self.seen, message_id);
        Ok(())
    }

    fn finish_job(&mut self, socket: &mut Socket<'_>) -> io::Result<()> {
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.worker.is_finished())
            && let Some(job) = self.job.take()
        {
            match job.worker.join() {
                Ok(Ok(result)) => {
                    respond(socket, &job.request, &job.stream, &result.text, true)?;
                    self.commands.remember_view(&job.owner, result);
                }
                Ok(Err(error)) => respond(socket, &job.request, &job.stream, &error, true)?,
                Err(_) => respond(
                    socket,
                    &job.request,
                    &job.stream,
                    "操作未完成，请查看当前状态。",
                    true,
                )?,
            }
        }
        Ok(())
    }

    fn reply<'a>(&mut self, frame: &'a Value) -> Option<(&'a str, &'a str, &'a str, Answer)> {
        let body = &frame["body"];
        if frame["cmd"] != "aibot_msg_callback" || body["aibotid"] != self.config.bot_id {
            return None;
        }
        let request = bounded(&frame["headers"]["req_id"], 128)?;
        let message = bounded(&body["msgid"], 128)?;
        if self
            .seen
            .iter()
            .chain(&self.write_seen)
            .any(|seen| seen == message)
        {
            return None;
        }
        let user = body["from"]["userid"].as_str()?;
        let kind = body["msgtype"].as_str()?;
        let answer = match body["chattype"].as_str()? {
            "single" if user == self.config.user_id && kind == "text" => {
                let text = bounded(&body["text"]["content"], 128)?;
                let access = Access::new(self.root, self.config, user, false);
                let query = actions::find(text.trim())
                    .filter(|found| found.place.admits(false) && access.allows(found.id))
                    .and_then(|found| Query::of(found.id));
                Answer::Text(match query {
                    Some(query) => self.status.snapshot().answer(self.root, query),
                    None => access.help(),
                })
            }
            "group" => {
                let chat_id = body["chatid"].as_str()?;
                if kind == "text"
                    && let Some(text) = bounded(&body["text"]["content"], 256)
                    && let Some(receipt) =
                        binding::capture(self.root, self.config, user, chat_id, text)
                {
                    return Some((request, message, user, Answer::Text(receipt.into())));
                }
                let group = self.config.group.as_ref()?;
                if chat_id != group.chat_id || !group.member_ids.iter().any(|id| id == user) {
                    return None;
                }
                let access = Access::new(self.root, self.config, user, true);
                if kind == "text" {
                    let text = body["text"]["content"].as_str()?;
                    if let Some(command) = after_mention(text, &group.bot_name) {
                        self.group_command(user, command, &access)
                    } else {
                        // Commands require a leading mention. Embedded mentions get help.
                        text.match_indices('@')
                            .any(|(index, _)| {
                                after_mention(&text[index..], &group.bot_name).is_some()
                            })
                            .then(|| Answer::Text(access.help()))?
                    }
                } else {
                    // Non-text group callbacks are mentions routed by WeCom.
                    Answer::Text(access.help())
                }
            }
            _ => return None,
        };
        Some((request, message, user, answer))
    }

    fn group_command(&mut self, user: &str, command: &str, access: &Access) -> Answer {
        let help = || Answer::Text(access.help());
        if command.len() > 384 {
            return help();
        }
        let (verb, argument) = actions::split(command);
        if verb == actions::CONFIRM {
            return self.commands.accept(user, argument, self.busy());
        }
        let Some(found) = actions::find(command).filter(|found| found.place.admits(true)) else {
            return help();
        };
        match access.check(found.id) {
            Err(Denied::Hidden) => return help(),
            Err(denied) => return Answer::Text(denied.message().into()),
            Ok(()) => {}
        }
        if let Some(query) = Query::of(found.id) {
            return Answer::Text(self.status.snapshot().answer(self.root, query));
        }
        match found.id {
            ActionId::VpnConnect => Answer::Work(Task::Vpn(VpnAction::Connect)),
            ActionId::VpnDisconnect => Answer::Work(Task::Vpn(VpnAction::Disconnect)),
            _ => self.commands.prepare(user, found).unwrap_or_else(help),
        }
    }

    fn card_message(&mut self, socket: &mut Socket<'_>, frame: &Value) -> io::Result<bool> {
        let body = &frame["body"];
        if frame["cmd"] != "aibot_msg_callback" || body["msgtype"] != "text" {
            return Ok(false);
        }
        let Some(visitor) = Visitor::authorized(self.config, body) else {
            return Ok(false);
        };
        let Some((request, message, raw)) = bounded(&frame["headers"]["req_id"], 128)
            .zip(bounded(&body["msgid"], 128))
            .zip(bounded(&body["text"]["content"], 512))
            .map(|((request, message), raw)| (request, message, raw))
        else {
            return Ok(false);
        };
        let text = if visitor.in_group() {
            let group = self.config.group.as_ref().expect("authorized group");
            let Some(text) = after_mention(raw, &group.bot_name) else {
                return Ok(false);
            };
            text.trim()
        } else {
            raw.trim()
        };
        if self
            .seen
            .iter()
            .chain(&self.write_seen)
            .any(|id| id == message)
        {
            return Ok(true);
        }
        let found = actions::find(text);
        let scores = found.is_some_and(|found| found.id == ActionId::NodeScores);
        if scores && !visitor.in_group() {
            return Ok(true);
        }
        let scores = scores && self.access(&visitor).allows(ActionId::NodeScores);
        if !scores && actions::is_known(text) {
            return Ok(false);
        }
        let busy = self.busy();
        let Some(cards) = self.cards.as_mut() else {
            if text == "菜单" {
                respond(
                    socket,
                    request,
                    &self.id("stream"),
                    "暂时无法创建菜单，请使用文字命令。",
                    true,
                )?;
                return Ok(true);
            }
            return Ok(false);
        };
        let action = if text == "菜单" {
            cards.clear_input(&visitor);
            Action::Menu
        } else if scores {
            cards.clear_input(&visitor);
            Action::Scores(scores::Command::Open)
        } else if busy && cards.has_input(&visitor) {
            respond(
                socket,
                request,
                &self.id("stream"),
                "已有操作正在执行，请稍后重新提交。",
                true,
            )?;
            return Ok(true);
        } else if let Some(input) = cards.take_input(&visitor) {
            let action = if text == "取消" {
                Ok(Action::Cancel)
            } else {
                input.submit(text)
            };
            match action {
                Ok(action) => action,
                Err(error) => {
                    cards.start_input(&visitor, input);
                    remember(&mut self.seen, message);
                    self.reply_card(
                        socket,
                        request,
                        &visitor,
                        View::new("请重新输入", error).menu(),
                    )?;
                    return Ok(true);
                }
            }
        } else {
            return Ok(false);
        };
        remember(&mut self.seen, message);
        self.card_action(socket, visitor, action, Some(request))?;
        Ok(true)
    }

    fn card_event(&mut self, socket: &mut Socket<'_>, frame: &Value) -> io::Result<()> {
        let body = &frame["body"];
        let event = &body["event"];
        if event["eventtype"] != "template_card_event" {
            return Ok(());
        }
        if body["msgtype"] != "event" {
            return Ok(());
        }
        let Ok(super::Config::Bot(current)) = super::load(self.root) else {
            return Ok(());
        };
        let Some(visitor) = Visitor::authorized(&current, body) else {
            eprintln!("企微按钮回调：机器人、会话或点击人未通过授权校验。");
            return Ok(());
        };
        let button = event.get("template_card_event").unwrap_or(event);
        let (Some(request), Some(id), Some(key)) = (
            bounded(&frame["headers"]["req_id"], 128),
            bounded(&button["task_id"], 128),
            bounded(&button["event_key"], 32),
        ) else {
            eprintln!("企微按钮回调：缺少有效的请求、卡片或按钮标识。");
            return Ok(());
        };
        let Some(message) =
            bounded(&body["msgid"], 128).or_else(|| body["msgid"].is_null().then_some(request))
        else {
            return Ok(());
        };
        if self
            .seen
            .iter()
            .chain(&self.write_seen)
            .any(|seen| seen == message)
        {
            return Ok(());
        }
        let busy = self.busy();
        let name = super::device_name(self.root);
        let Some(cards) = self.cards.as_mut() else {
            return Ok(());
        };
        let action = match cards.click(&visitor, id, key, busy) {
            Click::Ignore => return Ok(()),
            Click::Notice(text) => return update_card(socket, &name, request, id, &visitor, text),
            Click::Busy => {
                return respond(
                    socket,
                    request,
                    &self.id("stream"),
                    "已有操作正在执行，请稍后重试。",
                    true,
                );
            }
            Click::Run(action) => {
                eprintln!("企微按钮回调：已匹配卡片操作。");
                action
            }
        };
        update_card(
            socket,
            &name,
            request,
            id,
            &visitor,
            if action.needs_worker() {
                "执行中，完成后发送结果。"
            } else {
                "已收到操作。"
            },
        )?;
        cards.consume_confirmation(id);
        cards.clear_input(&visitor);
        remember(&mut self.seen, message);
        self.card_action(socket, visitor, action, None)
    }

    fn card_action(
        &mut self,
        socket: &mut Socket<'_>,
        visitor: Visitor,
        action: Action,
        request: Option<&str>,
    ) -> io::Result<()> {
        if let Action::Input(input) = action {
            let prompt = input.prompt();
            if let Some(cards) = &mut self.cards {
                cards.start_input(&visitor, input);
            }
            return self.deliver_card(
                socket,
                request,
                &visitor,
                View::new("等待输入", prompt).menu(),
            );
        }
        let Ok(super::Config::Bot(config)) = super::load(self.root) else {
            return Ok(());
        };
        if config.bot_id != self.config.bot_id || !visitor.still_allowed(&config) {
            return Ok(());
        }
        let access = Access::new(self.root, &config, &visitor.user, visitor.in_group());
        if let Action::Scores(command) = action {
            if !visitor.in_group() {
                return Ok(());
            }
            let view = match access.check(ActionId::NodeScores) {
                Ok(()) => self
                    .scores
                    .perform(self.root, &visitor, command, &self.stopping),
                Err(denied) => card_error(denied.message().into()),
            };
            return self.deliver_card(socket, request, &visitor, view);
        }
        let snapshot = self.status.snapshot();
        if !action.needs_worker() {
            let view = action
                .run(self.root, &visitor, &access, snapshot)
                .unwrap_or_else(card_error);
            return self.deliver_card(socket, request, &visitor, view);
        }
        if self.busy() {
            return self.deliver_card(
                socket,
                request,
                &visitor,
                card_error("已有操作正在执行，请稍后重试。".into()),
            );
        }
        if let Some(request) = request {
            respond(
                socket,
                request,
                &self.id("stream"),
                "执行中，完成后发送结果。",
                true,
            )?;
        }
        let root = self.root.to_path_buf();
        let actor = visitor.clone();
        match thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || action.run(&root, &actor, &access, snapshot))
        {
            Ok(worker) => self.card_job = Some(CardJob { visitor, worker }),
            Err(_) => self.deliver_card(
                socket,
                None,
                &visitor,
                card_error("无法启动操作，请重试。".into()),
            )?,
        }
        Ok(())
    }

    fn finish_card_job(&mut self, socket: &mut Socket<'_>) -> io::Result<()> {
        if self
            .card_job
            .as_ref()
            .is_some_and(|job| job.worker.is_finished())
            && let Some(job) = self.card_job.take()
        {
            let view = match job.worker.join() {
                Ok(Ok(view)) => view,
                Ok(Err(error)) => card_error(error),
                Err(_) => card_error("结果待核对，请重新读取实际状态。".into()),
            };
            if self.may_deliver(&job.visitor) {
                self.deliver_card(socket, None, &job.visitor, view)?;
            }
        }
        Ok(())
    }

    fn may_deliver(&self, visitor: &Visitor) -> bool {
        matches!(super::load(self.root), Ok(super::Config::Bot(config))
            if config.bot_id == self.config.bot_id && visitor.still_allowed(&config))
    }

    fn deliver_card(
        &mut self,
        socket: &mut Socket<'_>,
        request: Option<&str>,
        visitor: &Visitor,
        view: View,
    ) -> io::Result<()> {
        if let Some(request) = request {
            return self.reply_card(socket, request, visitor, view);
        }
        let view = view.permit(&self.access(visitor));
        let Some(cards) = &mut self.cards else {
            return Ok(());
        };
        let body = cards.issue(view, Audience::Person(visitor.clone()));
        let id = self.id("card");
        send_chat(
            socket,
            &id,
            visitor.destination(),
            json!({"msgtype": "template_card", "template_card": body}),
        )
    }

    fn reply_card(
        &mut self,
        socket: &mut Socket<'_>,
        request: &str,
        visitor: &Visitor,
        view: View,
    ) -> io::Result<()> {
        let view = view.permit(&self.access(visitor));
        let Some(cards) = &mut self.cards else {
            return Ok(());
        };
        let body = cards.issue(view, Audience::Person(visitor.clone()));
        send(
            socket,
            &json!({
                "cmd": "aibot_respond_msg",
                "headers": {"req_id": request},
                "body": {"msgtype": "template_card", "template_card": body},
            }),
        )
    }
}

fn record_card(root: &Path, outcome: Outcome) {
    let value: &[u8] = match outcome {
        Outcome::Accepted => b"accepted",
        Outcome::Rejected => b"rejected",
        Outcome::Unknown => b"unknown",
    };
    let _ = replace(&root.join(CARD_RECEIPT), value, 0o600);
}

fn send_chat(
    socket: &mut Socket<'_>,
    request: &str,
    chat: &str,
    mut body: Value,
) -> io::Result<()> {
    body["chatid"] = json!(chat);
    send(
        socket,
        &json!({"cmd": "aibot_send_msg", "headers": {"req_id": request}, "body": body}),
    )
}

pub(super) fn card_delivery_status(root: &Path) -> &'static str {
    use std::io::Read as _;
    let Some(value) = private_file(&root.join(CARD_RECEIPT))
        .ok()
        .and_then(|file| {
            let mut value = String::new();
            file.take(16).read_to_string(&mut value).ok()?;
            Some(value)
        })
    else {
        return "暂无记录";
    };
    match value.as_str() {
        "accepted" => "成功",
        "rejected" => "失败",
        "unknown" => "投递未知",
        _ => "状态未知",
    }
}

fn card_error(error: String) -> View {
    View::new("操作提示", error).menu()
}

fn update_card(
    socket: &mut Socket<'_>,
    title: &str,
    request: &str,
    id: &str,
    visitor: &Visitor,
    text: &str,
) -> io::Result<()> {
    send(
        socket,
        &json!({
            "cmd": "aibot_respond_update_msg",
            "headers": {"req_id": request},
            "body": {"response_type": "update_template_card", "userids": [visitor.user],
                     "template_card": cards::notice(id, title, text)},
        }),
    )
}

fn remember(seen: &mut VecDeque<String>, id: &str) {
    if seen.len() == 32 {
        seen.pop_front();
    }
    seen.push_back(id.into());
}

fn respond(
    socket: &mut Socket<'_>,
    request: &str,
    stream: &str,
    content: &str,
    finish: bool,
) -> io::Result<()> {
    send(
        socket,
        &json!({
            "cmd": "aibot_respond_msg",
            "headers": {"req_id": request},
            "body": {"msgtype": "stream", "stream": {"id": stream, "finish": finish, "content": content}},
        }),
    )
}

pub(super) fn after_mention<'a>(text: &'a str, bot_name: &str) -> Option<&'a str> {
    let suffix = text.trim().strip_prefix('@')?.strip_prefix(bot_name)?;
    let command = suffix.trim_start();
    (suffix.is_empty() || command.len() < suffix.len()).then_some(command)
}

fn bounded(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= max)
}

fn send(socket: &mut Socket<'_>, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    socket.send(&bytes)
}

fn receive(socket: &mut Socket<'_>, deadline: Instant) -> io::Result<Option<Value>> {
    socket
        .receive(deadline)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::from))
        .transpose()
}

struct Online(PathBuf);

impl Online {
    fn set(&self) {
        let _ = replace(&self.0, b"", 0o600);
    }

    fn clear(&self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(super) struct Stop {
    flag: Arc<AtomicBool>,
    hooks: Vec<SigId>,
}

impl Stop {
    pub(super) fn new() -> Result<Self, &'static str> {
        let mut stop = Self {
            flag: Arc::new(AtomicBool::new(false)),
            hooks: Vec::new(),
        };
        for signum in [signal::SIGTERM, signal::SIGINT, signal::SIGHUP] {
            stop.hooks.push(
                flag::register(signum, Arc::clone(&stop.flag))
                    .map_err(|_| "无法设置企微退出信号。")?,
            );
        }
        Ok(stop)
    }

    pub(super) fn requested(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            low_level::unregister(hook);
        }
    }
}
