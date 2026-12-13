#!/usr/bin/env python3
import base64
import hashlib
import json
import os
from pathlib import Path
import struct
import sys


if "-help" in sys.argv:
    print("-verify_hostname -verify_return_error")
    sys.exit(0)

root = Path(os.environ["WRT_PROXY_WECOM_TEST_ROOT"])
stdin, stdout = sys.stdin.buffer, sys.stdout.buffer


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


def reply_to(user, content):
    send({
        "cmd": "aibot_msg_callback", "headers": {"req_id": user},
        "body": {
            "aibotid": "testbot", "msgid": user, "from": {"userid": user},
            "chattype": "group", "chatid": "testgroup", "msgtype": "text",
            "text": {"content": content},
        },
    })
    while True:
        frame = receive()
        if frame.get("cmd") == "aibot_respond_msg" and frame["headers"]["req_id"] == user:
            return frame["body"]["stream"]["content"]
        if frame.get("cmd"):
            ack(frame)


headers = {}
while (line := stdin.readline()) not in (b"\r\n", b""):
    if b": " in line:
        name, value = line.rstrip().split(b": ", 1)
        headers[name.lower()] = value
accept = base64.b64encode(hashlib.sha1(
    headers[b"sec-websocket-key"] + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
stdout.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
             b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
stdout.flush()
subscription = receive()
assert subscription["cmd"] == "aibot_subscribe", subscription
ack(subscription)
replies = {user: reply_to(user, "@测试路由 状态") for user in ("teammate", "owner")}
draft = root / "replies.json.tmp"
draft.write_text(json.dumps(replies, ensure_ascii=False))
draft.replace(root / "replies.json")
stdin.read(1)
