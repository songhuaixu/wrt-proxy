#!/usr/bin/env python3
import base64
import hashlib
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import time
import traceback


if "-help" in sys.argv:
    print("-verify_hostname -verify_return_error")
    sys.exit(0)

root = Path(os.environ["WRT_PROXY_WECOM_TEST_ROOT"])
result = root / "peer-result"
stdin, stdout = sys.stdin.buffer, sys.stdout.buffer


def score_http():
    assert sys.argv[sys.argv.index("-proxy") + 1] == "127.0.0.1:17989"
    for flag in ("-verify_hostname", "-servername"):
        assert sys.argv[sys.argv.index(flag) + 1] == "ipinfo.cv"
    assert "-verify_return_error" in sys.argv
    assert sys.argv[sys.argv.index("-CAfile") + 1] == str(root / "etc/ssl/certs/ca-certificates.crt")
    node = (root / "score-node").read_text()
    if "-brief" in sys.argv:
        if node == "hidden" and not (root / "retry-score").exists():
            time.sleep(6)
        print("CONNECTION ESTABLISHED\nVerification: OK", file=sys.stderr, flush=True)
    for line in iter(stdin.readline, b""):
        method, path, protocol = line.decode().split()
        assert method == "GET" and protocol == "HTTP/1.1"
        headers = {}
        while (header := stdin.readline()) != b"\r\n":
            assert header
            name, value = header.decode().strip().split(":", 1)
            headers[name.lower()] = value.strip()
        assert headers["host"] == "ipinfo.cv"
        assert headers["connection"] == ("keep-alive" if path == "/ip" else "close")
        assert (root / "score-node").read_text() == node, "TLS crossed a node switch"
        with (root / "score-tls-requests").open("a") as trace:
            print(f"{os.getpid()} {path}", file=trace)
        # Both test transports use the same synthetic exits and scores.
        response = subprocess.run(
            [str(root / "bin/curl"), "--proxy", "http://127.0.0.1:17989", "https://ipinfo.cv" + path],
            capture_output=True,
        )
        if response.returncode != 0:
            return
        body, status = response.stdout.rsplit(b"\n", 1)
        stdout.write(b"HTTP/1.1 " + status + b" Response\r\n")
        if path == "/ip":
            close = "Connection: close\r\n" if node == "beta" else ""
            stdout.write(f"{close}Content-Length: {len(body)}\r\n\r\n".encode() + body)
        else:
            stdout.write(b"Transfer-Encoding: chunked\r\n\r\n")
            stdout.write(f"{len(body):x}\r\n".encode() + body + b"\r\n0\r\n\r\n")
        stdout.flush()
        if path != "/ip" or node in ("beta", "delta"):
            return


if "-proxy" in sys.argv:
    score_http()
    sys.exit(0)


def receive():
    flags, length = stdin.read(2)
    assert flags == 0x81 and length & 0x80
    length &= 0x7F
    if length == 126:
        length, = struct.unpack("!H", stdin.read(2))
    mask = stdin.read(4)
    payload = bytes(byte ^ mask[i % 4] for i, byte in enumerate(stdin.read(length)))
    return json.loads(payload)


def send(message):
    payload = json.dumps(message).encode()
    if len(payload) < 126:
        stdout.write(bytes((0x81, len(payload))))
    else:
        stdout.write(b"\x81\x7e" + struct.pack("!H", len(payload)))
    stdout.write(payload)
    stdout.flush()


def ack(frame):
    send({"headers": frame["headers"], "errcode": 0})


def group_message(req, content, user="owner", chat="testgroup", kind="group"):
    send({
        "cmd": "aibot_msg_callback", "headers": {"req_id": req},
        "body": {
            "aibotid": "testbot", "msgid": req, "from": {"userid": user},
            "chattype": kind, "chatid": chat, "msgtype": "text",
            "text": {"content": content},
        },
    })


def button(card, label):
    number = next(line.split(". ", 1)[0] for line in card["sub_title_text"].splitlines()
                  if line.partition(". ")[2] == label)
    return next(item["key"] for item in card["button_list"] if item["text"] == number)


def click(req, card, label, user="owner", chat="testgroup", msgid=None, *, flat=False):
    details = {"task_id": card["task_id"], "event_key": button(card, label)}
    event = {"eventtype": "template_card_event"}
    event.update(details if flat else {"template_card_event": details})
    send({
        "cmd": "aibot_event_callback", "headers": {"req_id": req},
        "body": {
            "aibotid": "testbot", "msgid": msgid or req, "from": {"userid": user},
            "chattype": "group", "chatid": chat, "msgtype": "event",
            "event": event,
        },
    })


def update(req, card, user="owner"):
    frame = receive()
    assert frame["cmd"] == "aibot_respond_update_msg", frame
    assert frame["headers"]["req_id"] == req, frame
    assert frame["body"]["response_type"] == "update_template_card", frame
    assert frame["body"]["userids"] == [user], frame
    assert frame["body"]["template_card"]["task_id"] == card["task_id"], frame
    return frame["body"]["template_card"]["sub_title_text"]


def followup(title):
    frame = receive()
    assert frame["cmd"] == "aibot_send_msg" and frame["body"]["chatid"] == "testgroup", frame
    assert frame["body"]["msgtype"] == "template_card", frame
    card = frame["body"]["template_card"]
    assert card["main_title"]["title"] == title, card
    ack(frame)
    return card


def menu_page(req, label, title):
    group_message(req + "-menu", "@测试路由 菜单")
    frame = receive()
    assert frame["cmd"] == "aibot_respond_msg", frame
    return open_card(req, frame["body"]["template_card"], label, title)


def open_card(req, card, label, title):
    click(req, card, label)
    update(req, card)
    return followup(title)


def exit_scores():
    request_log = root / "score-requests"
    request_log.write_text("")
    (root / "score-tls-requests").write_text("")
    inventory = root / "all-scores"
    stamp = "2026-12-04T11:03:00Z"
    names = [
        ("Alpha | 2x", 30), ("Mirror | 0.5x", 12), ("Beta | 1x", 40),
        ("Delta", 19), ("Hidden fixture-token", 60),
    ]
    proxies = [{"name": name, "alive": True, "history": [{"delay": delay, "time": stamp}]}
               for name, delay in names]
    payload = json.dumps({"proxies": proxies})
    inventory.write_text(payload)

    command = "@测试路由 全量节点评分"
    group_message("score-unknown-member", command, user="unknown")
    group_message("score-wrong-chat", command, chat="othergroup")
    group_message("score-private", "全量节点评分", chat="owner", kind="single")
    group_message("score-missing-mention", "全量节点评分")
    group_message("score-open", command, user="teammate")
    response = receive()
    assert response["headers"]["req_id"] == "score-open", response
    entry = response["body"]["template_card"]
    assert entry["main_title"]["title"] == "出口评分", entry
    assert request_log.read_text() == ""

    click("score-unapproved-click", entry, "开始全量查询", user="unknown")
    click("score-other-click", entry, "开始全量查询", user="teammate", chat="othergroup")
    click("score-not-issuer", entry, "开始全量查询")
    click("score-start", entry, "开始全量查询", user="teammate")
    update("score-start", entry, "teammate")
    followup("评分查询中")
    group_message("score-status", "@测试路由 状态")
    assert receive()["headers"]["req_id"] == "score-status"
    group_message("score-owner", command)
    response = receive()
    assert response["headers"]["req_id"] == "score-owner", response
    assert response["body"]["template_card"]["main_title"]["title"] == "评分查询中", response
    (root / "status-checked").touch()
    full = followup("全量节点评分")
    assert "有评分 3/5" in full["sub_title_text"], full
    assert full["horizontal_content_list"][1] == {"keyname": "1 · 2个同出口", "value": "92分 · 8.8.8.8"}, full
    initial = request_log.read_text().splitlines()
    assert initial == ["ip alpha", "score 8.8.8.8", "ip mirror",
                       "ip beta", "score 9.9.9.9", "ip delta", "score 1.1.1.1"], initial

    group_message("score-cached", command)
    cached = receive()["body"]["template_card"]
    expanded = open_card("score-expand", cached, "展开 1", "同出口节点")
    assert expanded["horizontal_content_list"][2]["keyname"].startswith("1 Alpha"), expanded
    assert expanded["horizontal_content_list"][-1]["keyname"].startswith("2 Mirror"), expanded
    assert expanded["horizontal_content_list"][-1]["value"] == "92分 · 12ms · 0.5×", expanded
    detailed = open_card("score-detail", expanded, "详情 2", "出口评分详情")
    assert {"keyname": "出口 IP", "value": "8.8.8.8"} in detailed["horizontal_content_list"], detailed
    assert all(any(row["keyname"] == name for row in detailed["horizontal_content_list"])
               for name in ("查 IP 时间", "评分时间", "延迟时间")), detailed
    other = open_card("score-next", cached, "下一页", "全量节点评分")
    assert "无记录" in other["horizontal_content_list"][1]["value"], other
    assert "IP超时" in other["horizontal_content_list"][2]["value"], other
    assert "fixture-token" not in json.dumps(other), other

    options = open_card("score-options", cached, "排序与补查", "评分排序与补查")
    by_latency = open_card("score-latency", options, "延迟升序", "全量节点评分")
    assert "12ms" in by_latency["horizontal_content_list"][1]["value"], by_latency
    assert "19ms" in by_latency["horizontal_content_list"][2]["value"], by_latency
    by_multiplier = open_card("score-multiplier", options, "倍率升序", "全量节点评分")
    assert by_multiplier["horizontal_content_list"][1]["value"].endswith("0.5×"), by_multiplier
    assert by_multiplier["horizontal_content_list"][2]["value"].endswith("1×"), by_multiplier
    assert request_log.read_text().splitlines() == initial

    inventory.write_text(json.dumps({"proxies": [*proxies[:-1], {"name": "changed", "alive": True}]}))
    open_card("score-retry-stale", options, "只补查缺分", "评分查询中")
    rejected = followup("出口评分")
    assert "节点列表已变更" in rejected["sub_title_text"], rejected
    assert request_log.read_text().splitlines() == initial
    inventory.write_text(payload)
    (root / "retry-score").touch()
    open_card("score-retry", options, "只补查缺分", "评分查询中")
    updated = followup("全量节点评分")
    assert "有评分 5/5" in updated["sub_title_text"] and "本轮查 2" in updated["sub_title_text"], updated
    assert request_log.read_text().splitlines() == initial + ["score 1.1.1.1", "ip hidden"]
    transport = [line.split(" ", 1) for line in (root / "score-tls-requests").read_text().splitlines()]
    pids, paths = zip(*transport)
    assert list(paths) == [
        "/ip", "/api/seo/pages/ip/8.8.8.8", "/ip", "/ip", "/api/seo/pages/ip/9.9.9.9",
        "/ip", "/api/seo/pages/ip/1.1.1.1", "/api/seo/pages/ip/1.1.1.1", "/ip",
    ]
    assert pids[0] == pids[1], "alpha must reuse its TLS connection"
    assert len(set(pids[1:])) == len(pids) - 1, "other nodes and closed sessions must reconnect"
    final_page = open_card("score-zero", updated, "下一页", "全量节点评分")
    assert "0分" in final_page["horizontal_content_list"][1]["value"], final_page
    stale = open_card("score-old-card", options, "只补查缺分", "出口评分")
    assert "已更新" in stale["sub_title_text"], stale
    assert (root / "score-node").read_text() == "REJECT"
    assert not (root / "node-writes").exists()

    (root / "change-exit").touch()
    request_log.write_text("")
    warm_options = open_card("warm-options", updated, "排序与补查", "评分排序与补查")
    warm_modes = open_card("warm-modes", warm_options, "重新全量查询", "重新全量查询")
    open_card("warm-start", warm_modes, "查出口并复用评分", "评分查询中")
    warm = followup("全量节点评分")
    assert "复用 1 个出口评分" in warm["sub_title_text"], warm
    warm_requests = request_log.read_text().splitlines()
    assert warm_requests == ["ip alpha", "ip mirror", "ip beta", "score 9.9.9.10",
                             "ip delta", "score 1.1.1.1", "ip hidden"], warm_requests

    request_log.write_text("")
    force_options = open_card("force-options", warm, "排序与补查", "评分排序与补查")
    force_modes = open_card("force-modes", force_options, "重新全量查询", "重新全量查询")
    open_card("force-start", force_modes, "强制刷新评分", "评分查询中")
    forced = followup("全量节点评分")
    assert "复用" not in forced["sub_title_text"], forced
    assert request_log.read_text().splitlines() == [
        "ip alpha", "score 8.8.8.8", "ip mirror", "ip beta", "score 9.9.9.10",
        "ip delta", "score 1.1.1.1", "ip hidden",
    ]
    inventory.unlink()


def exchange():
    headers = {}
    while (line := stdin.readline()) not in (b"\r\n", b""):
        if b": " in line:
            name, value = line.rstrip().split(b": ", 1)
            headers[name.lower()] = value
    key = headers[b"sec-websocket-key"]
    accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
    stdout.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
    stdout.flush()
    subscription = receive()
    assert subscription["cmd"] == "aibot_subscribe", subscription
    ack(subscription)

    group_message("menu", "@测试路由 菜单")
    response = receive()
    assert response["cmd"] == "aibot_respond_msg", response
    assert response["headers"]["req_id"] == "menu", response
    menu = response["body"]["template_card"]
    assert menu["card_type"] == "button_interaction", menu
    assert [item["text"] for item in menu["button_list"]] == list("123456"), menu
    assert "1. 概览与诊断" in menu["sub_title_text"] and "6. 设置与自检" in menu["sub_title_text"], menu

    click("vpn", menu, "内网 VPN")
    update("vpn", menu)
    panel = followup("内网 VPN")
    click("preview", panel, "断开", flat=True)
    update("preview", panel)
    confirm = followup("断开内网 VPN")
    assert not (root / "vpn-changes").exists()

    click("wrong-member", confirm, "确认", user="teammate")
    click("wrong-group", confirm, "确认", chat="othergroup")
    click("confirm", confirm, "确认")
    update("confirm", confirm)
    done = followup("断开内网 VPN")
    assert "已断开" in done["sub_title_text"], done
    click("replayed", confirm, "确认", msgid="confirm")
    click("repeated", confirm, "确认")
    assert "已处理" in update("repeated", confirm)
    assert (root / "vpn-changes").read_text() == "stop\n"
    audit = (root / "etc/wrt-proxy-wecom-history.jsonl").read_text()
    assert len({json.loads(line)["id"] for line in audit.splitlines()}) == 1, audit
    latest = audit.splitlines()[-1]
    assert "断开内网 VPN" in latest and "已处理" in latest and "test-secret" not in audit, audit

    network = menu_page("network", "概览与诊断", "概览与诊断")
    wait = open_card("route", network, "查分流", "等待输入")
    assert "域名" in wait["sub_title_text"], wait
    group_message("route-target", "@测试路由 example.com")
    progress = receive()
    assert progress["cmd"] == "aibot_respond_msg", progress
    route = followup("实际分流命中")
    assert "[已隐藏]" in json.dumps(route, ensure_ascii=False), route
    assert "fixture-token" not in json.dumps(route), route

    page = menu_page("nodes", "节点与分组", "节点与分组")
    groups = open_card("groups", page, "查看分组", "策略分组")
    members = open_card("members", groups, "PROXY", "PROXY")
    picked = open_card("member", members, "2 second", "second")
    delay = open_card("probe", picked, "测速", "节点测速")
    assert delay["horizontal_content_list"][0]["value"] == "37 ms", delay
    options = open_card("options", members, "分组详情与操作", "PROXY")
    recommended = open_card("recommend", options, "推荐备用节点", "备用节点建议")
    assert {"keyname": "候选 2", "value": "second\n37 ms · 风险 27"} in recommended["horizontal_content_list"], recommended
    assert all(row["value"].endswith("+0800") for row in recommended["horizontal_content_list"]
               if row["keyname"] in ("测速时间", "评分时间")), recommended
    assert "8.8.8.8" not in json.dumps(recommended), recommended
    candidate = open_card("candidate", recommended, "查看候选 2", "候选节点 2")
    assert candidate["sub_title_text"].startswith("second"), candidate
    assert button(candidate, "选择此节点"), candidate
    comparison = open_card("back-to-comparison", candidate, "返回对比", "备用节点建议")
    assert comparison["horizontal_content_list"] == recommended["horizontal_content_list"], comparison
    assert (root / "score-node").read_text() == "REJECT"
    assert not (root / "node-writes").exists()
    exit_scores()

    stale = open_card("stale-preview", picked, "切换到此成员", "切换节点")
    (root / "group-pin").write_text("first\n")
    stale_outcome = open_card("stale-apply", stale, "确认", "操作提示")
    assert "状态已变化" in stale_outcome["sub_title_text"], stale_outcome
    assert not (root / "node-writes").exists()
    node_confirm = open_card("node-preview", picked, "切换到此成员", "切换节点")
    node_result = open_card("node-apply", node_confirm, "确认", "切换节点")
    assert node_result["horizontal_content_list"][0]["value"] == "second", node_result
    assert (root / "node-writes").read_text() == "changed\n"

    page = menu_page("subscriptions", "订阅", "订阅")
    subscriptions = open_card("subscription-list", page, "查看订阅", "订阅列表")
    detail = open_card("subscription-detail", subscriptions, "primary", "订阅 · primary")
    assert "private-subscription" not in json.dumps(detail), detail
    assert "暂无流量统计" in detail["sub_title_text"], detail

    page = menu_page("history", "告警与历史", "告警与历史")
    entries = open_card("operation-list", page, "操作记录", "操作记录")
    record = open_card("operation-record", entries, "查看记录 2", "断开内网 VPN")
    assert not any(row["keyname"] == "发起账号" for row in record["horizontal_content_list"]), record

    stamp = int(time.time()) - 120
    incident_id = f"fault-3-{stamp}"
    with (root / "etc/wrt-proxy-wecom-history.jsonl").open("a") as log:
        print(json.dumps({"version": 1, "id": incident_id, "at": stamp,
                          "kind": {"Fault": {"service": 3}}, "label": "分流出口",
                          "summary": "分流出口 · 异常",
                          "detail": "测试出口故障\n掉线时间 2026-12-05 04:42:41 +0000"}), file=log)
    weekly = open_card("weekly", page, "最近 7 天网络周报", "最近 7 天网络周报")
    assert any(row == {"keyname": "分流出口", "value": "1次 · 最长— · 待恢复1"}
               for row in weekly["horizontal_content_list"]), weekly
    incident_list = open_card("weekly-outlet", weekly, "分流出口时间线", "故障与告警时间线")
    incident = open_card("incident", incident_list, "查看记录 1", "分流出口")
    assert {"keyname": "掉线时间", "value": "2026-12-05 12:42:41 +0800"} in incident["horizontal_content_list"], incident
    follow_up = open_card("follow-up", incident, "故障跟进", "分流出口 · 故障跟进")
    assert any(row["value"] == incident_id for row in follow_up["horizontal_content_list"]), follow_up
    assert any(row["keyname"] == "开始时间" and row["value"].endswith("+0800")
               for row in follow_up["horizontal_content_list"]), follow_up
    retest = open_card("recheck", follow_up, "立即复测", "分流出口 · 复测")
    assert "无法复测" in retest["sub_title_text"], retest
    handling = open_card("handle", follow_up, "标记已处理", "标记已处理")
    open_card("handle-confirm", handling, "确认", "标记已处理")
    muting = open_card("mute", follow_up, "静音 30 分钟", "静音 30 分钟")
    muted = open_card("mute-confirm", muting, "确认", "分流出口 · 故障跟进")
    assert any(row["value"].startswith("静音至") for row in muted["horizontal_content_list"]), muted
    assert int((root / "etc/wrt-proxy-wecom-muted-3").read_text()) > int(time.time())
    # The history appends each version of a record; the last one is current.
    incident_record = [json.loads(line) for line in (root / "etc/wrt-proxy-wecom-history.jsonl").read_text().splitlines()
                       if json.loads(line)["id"] == incident_id][-1]
    assert incident_record["fault"]["handled_at"] is not None, incident_record

    page = menu_page("settings", "设置与自检", "设置与自检")
    settings = open_card("wecom-settings", page, "企微自检与群绑定", "企微设置与自检")
    doctor = open_card("doctor", settings, "查看运行与绑定状态", "企微自检")
    assert "test-secret" not in json.dumps(doctor), doctor


signal.alarm(31)
try:
    exchange()
except Exception:
    result.write_text(traceback.format_exc())
    sys.exit(1)
result.write_text("passed\n")
# Keep the transport open until the bot handles SIGTERM.
stdin.read(1)
