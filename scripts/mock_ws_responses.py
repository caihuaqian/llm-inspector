#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""OpenAI Responses WebSocket 的本地 mock（100 号 C）。

只用 Python 标准库，不依赖任何第三方包。一个脚本三种角色：

    服务端  python3 mock_ws_responses.py --server --port 8791 [--tls-cert c.pem --tls-key k.pem]
    客户端  python3 mock_ws_responses.py --client --url wss://localhost:8791/v1/responses [--ca ca.pem]
    自检    python3 mock_ws_responses.py --self-test

服务端按真实协议回事件：每收到一帧 response.create，分配递增的 resp_<n>，
推 response.created → … → 终态。请求里的内容决定这一轮的走向：

    input 为空          预热帧：正常完成，没有输出，用量为零
    __TOOL__           这一轮回 custom_tool_call（服务端形态：比客户端回放多一个 metadata）
    __DROP_MID_TURN__  推完 response.created 就直接关 TCP（模拟半途断流）

客户端按 codex 的实测形态（113 号）跑三段连接。请求没有顶层的 instructions / tools，
每帧 store:false，预热之后的帧都带 previous_response_id：

    #1  预热 → 全量首帧（带引用，指向预热）→ 增量（触发工具调用）→ 增量（工具结果）
    #2  预热 → 重连的全量帧（带引用，指向预热；历史里的工具调用是客户端回放的形态）
    #3  预热 → 新任务的第一帧（不带引用）→ 半途断流

真机联调（84 号纪律）：让 LIS 捕获本脚本时只配 python3 这一个进程的临时规则，
验证完随手移除；url 指向被测的 LIS 入口时，--ca 给 LIS 的 CA 证书。
"""

import argparse
import base64
import hashlib
import json
import os
import socket
import ssl
import struct
import sys
import threading
import time

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MODEL = "gpt-mock"
U1 = "把这几行改成主动语态"
U2 = "__TOOL__ 看看目录里有什么"
U4 = "谢了，再总结一句"
MARK_TOOL = "__TOOL__"
MARK_DROP = "__DROP_MID_TURN__"
TOOL_NAME = "exec"
TOOL_ARGS = "ls"
TOOL_OUTPUT = "README.md\nsrc\n"
TERMINAL = {"response.completed", "response.done", "response.incomplete",
            "response.failed", "response.cancelled", "error"}


# ―― 帧读写（RFC 6455，不压缩）――

class Link:
    """一条已握手或待握手的连接。客户端方向的帧带掩码（mask=True），服务端方向不带。"""

    def __init__(self, sock, mask):
        self.sock = sock
        self.mask = mask
        self.buf = b""
        self.counter = 0

    def recv_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self.buf)))
            if not chunk:
                raise ConnectionError("对端关闭了连接")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def read_frame(self):
        """返回 (fin, opcode, payload)；对端关闭抛 ConnectionError"""
        b0, b1 = self.recv_exact(2)
        fin, opcode = b0 & 0x80, b0 & 0x0F
        masked, length = b1 & 0x80, b1 & 0x7F
        if length == 126:
            length = struct.unpack("!H", self.recv_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", self.recv_exact(8))[0]
        mask = self.recv_exact(4) if masked else None
        payload = self.recv_exact(length) if length else b""
        if mask:
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        return fin, opcode, payload

    def send_frame(self, opcode, payload):
        head = bytes([0x80 | opcode])
        flag, n = (0x80 if self.mask else 0), len(payload)
        if n < 126:
            head += bytes([flag | n])
        elif n < 65536:
            head += bytes([flag | 126]) + struct.pack("!H", n)
        else:
            head += bytes([flag | 127]) + struct.pack("!Q", n)
        if self.mask:
            key = os.urandom(4)
            self.sock.sendall(head + key + bytes(b ^ key[i % 4] for i, b in enumerate(payload)))
        else:
            self.sock.sendall(head + payload)

    def read_message(self):
        """读一条完整消息。返回 (kind, payload)；kind 为 "text"/"binary"/"close"。
        连接结束抛 ConnectionError；ping 当场回 pong。"""
        kind, data = None, b""
        while True:
            fin, opcode, payload = self.read_frame()
            if opcode == 8:
                return "close", payload
            if opcode == 9:
                self.send_frame(0xA, payload)
                continue
            if opcode == 0xA:
                continue
            if opcode in (1, 2):
                kind = "text" if opcode == 1 else "binary"
            data += payload
            if fin:
                return kind, data

    def send_text(self, obj):
        self.send_frame(1, json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode())

    def close(self):
        try:
            self.send_frame(8, struct.pack("!H", 1000))
            self.sock.settimeout(1.0)
            try:
                while self.read_message()[0] != "close":
                    pass
            except (ConnectionError, OSError, socket.timeout):
                pass
        except OSError:
            pass
        finally:
            self.sock.close()


def handshake(link, is_server):
    """HTTP/1.1 Upgrade 握手。服务端回 101；客户端校验 101。"""
    if is_server:
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = link.sock.recv(4096)
            if not chunk:
                raise ConnectionError("握手前连接就关了")
            head += chunk
            if len(head) > 65536:
                raise ValueError("握手请求头过长")
        head, _, rest = head.partition(b"\r\n\r\n")
        headers = {}
        for line in head.split(b"\r\n")[1:]:
            k, _, v = line.partition(b":")
            headers[k.strip().lower().decode()] = v.strip().decode()
        upgrade_ok = ("websocket" in headers.get("upgrade", "").lower()
                      and "upgrade" in headers.get("connection", "").lower())
        if not upgrade_ok or "sec-websocket-key" not in headers:
            link.sock.sendall(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            raise ValueError("不是 WebSocket 升级请求")
        link.buf = rest
        accept = base64.b64encode(
            hashlib.sha1((headers["sec-websocket-key"] + GUID).encode()).digest()).decode()
        link.sock.sendall(("HTTP/1.1 101 Switching Protocols\r\n"
                           "Upgrade: websocket\r\n"
                           "Connection: Upgrade\r\n"
                           f"Sec-WebSocket-Accept: {accept}\r\n\r\n").encode())
    else:
        key = base64.b64encode(os.urandom(16)).decode()
        link.sock.sendall((f"GET {link.path} HTTP/1.1\r\n"
                           f"Host: {link.hostheader}\r\n"
                           "Upgrade: websocket\r\n"
                           "Connection: Upgrade\r\n"
                           f"Sec-WebSocket-Key: {key}\r\n"
                           "Sec-WebSocket-Version: 13\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = link.sock.recv(4096)
            if not chunk:
                raise ConnectionError("握手时对端关闭了连接")
            head += chunk
            if len(head) > 65536:
                raise ValueError("握手响应头过长")
        head, _, rest = head.partition(b"\r\n\r\n")
        link.buf = rest
        status = head.split(b"\r\n", 1)[0].decode(errors="replace")
        if " 101 " not in status + " ":
            raise ConnectionError(f"升级失败：{status}")


# ―― 双方共用：这一轮服务端会怎么答（客户端拼全量历史时要用同样的内容）――

def user(text):
    return {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}


def reply_text(user_text):
    return "收到：" + user_text


def input_texts(req):
    out = []
    for item in req.get("input") or []:
        content = item.get("content")
        if isinstance(content, list):
            out += [p.get("text", "") for p in content if isinstance(p, dict)]
        elif isinstance(content, str):
            out.append(content)
    return out


def next_event_id():  # 每条事件一个递增序号，仅用于像真
    n = 0
    while True:
        n += 1
        yield n


_EVENT_ID = next_event_id()


def ev(kind, rid, **fields):
    e = {"type": kind, "event_id": "evt_%d" % next(_EVENT_ID)}
    if rid:
        e["response_id"] = rid
    e.update(fields)
    return e


def created(rid, seq):
    return ev("response.created", rid, sequence_number=seq,
              response={"id": rid, "object": "response", "status": "in_progress",
                        "model": MODEL, "output": []})


def completed(rid, seq, output, input_tokens, output_tokens):
    return ev("response.completed", rid, sequence_number=seq,
              response={"id": rid, "object": "response", "status": "completed", "model": MODEL,
                        "output": output,
                        "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens,
                                  "total_tokens": input_tokens + output_tokens,
                                  "input_tokens_details": {"cached_tokens": 0},
                                  "output_tokens_details": {"reasoning_tokens": 0}}})


def tool_call_item(rid, arguments, with_transient):
    """工具调用条目。with_transient 是服务端发来的形态：比客户端回放多一个 metadata（实录如此）。
    其余键——id、status、internal_chat_message_metadata_passthrough——两边都有。
    120 号裁定不归一化，两种形态各算各的 id"""
    item = {"type": "custom_tool_call", "call_id": "call_%s" % rid, "name": TOOL_NAME,
            "input": arguments, "id": "ctc_%s" % rid, "status": "completed",
            "internal_chat_message_metadata_passthrough": {"k": 1}}
    if with_transient:
        item["metadata"] = {"turn_id": rid}
    return item


def message_item(text, with_transient):
    item = {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]}
    if with_transient:
        item.update(id="msg_x", status="completed")
        item["content"][0]["annotations"] = []
    return item


REPLY_AFTER_TOOL = "工具输出我看过了。"


def classify(req):
    """按请求内容决定这一轮的走向：drop / warm / after_tool / tool / text"""
    items = req.get("input") or []
    last_item = items[-1] if items else {}
    texts = input_texts(req)
    if MARK_DROP in "\n".join(texts):
        return "drop"
    if not items:
        return "warm"
    if isinstance(last_item, dict) and last_item.get("type") == "custom_tool_call_output":
        return "after_tool"
    if MARK_TOOL in (texts[-1] if texts else ""):
        return "tool"
    return "text"


def turn_plan(rid, req, n):
    """这一轮：(事件序列, 推完后是否直接断线)。客户端拼全量历史时按同一套规则算回答。"""
    texts = input_texts(req)
    last = texts[-1] if texts else ""
    kind = classify(req)
    if kind == "drop":
        return [created(rid, 0)], True
    if kind == "warm":
        return [created(rid, 0), completed(rid, 1, [], 0, 0)], False
    if kind == "tool":
        call = tool_call_item(rid, TOOL_ARGS, with_transient=True)
        return [
            created(rid, 0),
            ev("response.output_item.added", rid, sequence_number=1, output_index=0,
               item=tool_call_item(rid, "", with_transient=True)),
            ev("response.custom_tool_call_input.delta", rid, sequence_number=2,
               output_index=0, item_id=call["id"], delta=TOOL_ARGS),
            ev("response.output_item.done", rid, sequence_number=3, output_index=0, item=call),
            completed(rid, 4, [call], 90, 9),
        ], False
    text = REPLY_AFTER_TOOL if kind == "after_tool" else reply_text(last)
    item = message_item(text, with_transient=True)
    return [
        created(rid, 0),
        ev("response.output_item.added", rid, sequence_number=1, output_index=0,
           item=message_item("", with_transient=True)),
        ev("response.output_text.delta", rid, sequence_number=2, output_index=0,
           item_id=item["id"], content_index=0, delta=text),
        ev("response.output_item.done", rid, sequence_number=3, output_index=0, item=item),
        completed(rid, 4, [item], 100 + 10 * n, 5),
    ], False


# ―― 服务端 ――

def serve_connection(sock, counter, lock):
    link = Link(sock, mask=False)
    try:
        handshake(link, is_server=True)
        while True:
            kind, payload = link.read_message()
            if kind == "close":
                link.send_frame(8, payload)
                break
            if kind != "text":
                break
            try:
                req = json.loads(payload.decode("utf-8"))
            except ValueError:
                continue
            if req.get("type") != "response.create":
                continue
            with lock:
                counter[0] += 1
                n = counter[0]
            rid = "resp_%d" % n
            events, drop = turn_plan(rid, req, n)
            for e in events:
                link.send_text(e)
            if drop:
                # 模拟半途断流：不挥手，直接关
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER,
                                struct.pack("ii", 1, 0))
                return
    except (ConnectionError, OSError, ValueError):
        pass
    finally:
        try:
            sock.close()
        except OSError:
            pass


def run_server(host, port, cert=None, key=None, ready_file=None):
    """一直服务到进程被杀。监听成功后在 stdout 打一行 LISTENING <port>。"""
    ctx = None
    if cert:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(cert, key)
    listener = socket.create_server((host, port), backlog=16)
    port = listener.getsockname()[1]
    print("LISTENING %d" % port, flush=True)
    counter, lock = [0], threading.Lock()
    while True:
        sock, _ = listener.accept()
        if ctx:
            try:
                sock = ctx.wrap_socket(sock, server_side=True)
            except (ssl.SSLError, OSError):
                sock.close()
                continue
        threading.Thread(target=serve_connection, args=(sock, counter, lock), daemon=True).start()


# ―― 客户端剧本 ――

def parse_url(url):
    scheme, rest = url.split("://", 1)
    hostport, _, path = rest.partition("/")
    host, _, port = hostport.partition(":")
    return scheme, host, int(port or (443 if scheme == "wss" else 80)), "/" + path


def connect(url, ca):
    scheme, host, port, path = parse_url(url)
    sock = socket.create_connection((host, port), timeout=15)
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    if scheme == "wss":
        if ca:
            ctx = ssl.create_default_context(cafile=ca)
        else:
            ctx = ssl.create_default_context()
            ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE
        sock = ctx.wrap_socket(sock, server_hostname=host)
    link = Link(sock, mask=True)
    link.path, link.hostheader = path, "%s:%d" % (host, port)
    handshake(link, is_server=False)
    return link


def turn(link, req):
    """发一轮请求，读到终态为止。返回终态事件；连接在终态之前断开返回 None。"""
    link.send_text(dict(req, type="response.create"))
    try:
        while True:
            kind, payload = link.read_message()
            if kind != "text":
                return None
            e = json.loads(payload.decode("utf-8"))
            if e.get("type") in TERMINAL:
                return e
    except ConnectionError:
        return None


def create(prev, inputs):
    """codex 形态的一帧：没有顶层的 instructions / tools，store:false，带引用"""
    req = {"model": MODEL, "stream": True, "store": False, "tool_choice": "auto", "input": inputs}
    if prev:
        req["previous_response_id"] = prev
    return req


def warm():
    """预热帧：input 为空"""
    return create(None, [])


def tool_output(call_id):
    return {"type": "custom_tool_call_output", "call_id": call_id, "output": TOOL_OUTPUT}


def run_script(url, ca):
    """三段连接剧本。返回每轮的 (标签, 终态事件)；断流那轮终态为 None。"""
    turns = []

    # 连接 #1：预热 → 全量首帧 → 两轮增量
    link = connect(url, ca)
    w = turn(link, warm())
    turns.append(("warm1", w))
    t1 = turn(link, create(w["response"]["id"], [user(U1)]))
    turns.append(("turn1", t1))
    t2 = turn(link, create(t1["response"]["id"], [user(U2)]))
    turns.append(("turn2", t2))
    call_id = t2["response"]["output"][0]["call_id"]
    t3 = turn(link, create(t2["response"]["id"], [tool_output(call_id)]))
    turns.append(("turn3", t3))
    link.close()

    # 连接 #2：重连。先预热，再发带引用的全量历史。历史里的工具调用是客户端回放的形态：
    # 实录里它比服务端形态少一个 metadata，其余键都在
    sent = t2["response"]["output"][0]
    echoed = {k: v for k, v in sent.items() if k != "metadata"}
    history = [
        user(U1),
        message_item(reply_text(U1), with_transient=False),
        user(U2),
        echoed,
        tool_output(call_id),
        message_item(REPLY_AFTER_TOOL, with_transient=False),
        user(U4),
    ]
    link = connect(url, ca)
    w = turn(link, warm())
    turns.append(("warm2", w))
    t4 = turn(link, create(w["response"]["id"], history))
    turns.append(("turn4", t4))
    link.close()

    # 连接 #3：预热 → 新任务的第一帧（不带引用）→ 半途断流
    link = connect(url, ca)
    w = turn(link, warm())
    turns.append(("warm3", w))
    dropped = turn(link, create(None, [user("看看目录 " + MARK_DROP)]))
    turns.append(("drop", dropped))
    link.sock.close()
    return turns


def check(turns):
    """剧本自身的预期：预热正常完成且没有输出；四轮都 completed、响应 id 递增；
    第二轮是服务端形态的工具调用；断流那轮没有终态"""
    by = dict(turns)
    for label, rid in [("warm1", "resp_1"), ("warm2", "resp_5"), ("warm3", "resp_7")]:
        e = by[label]
        if not e or e["response"].get("status") != "completed" or e["response"]["output"]:
            raise AssertionError("%s 预热应正常完成且没有输出：%r" % (label, e))
        if e["response"]["id"] != rid:
            raise AssertionError("%s 的响应 id 是 %s，应为 %s" % (label, e["response"]["id"], rid))
    for label, rid in [("turn1", "resp_2"), ("turn2", "resp_3"), ("turn3", "resp_4"), ("turn4", "resp_6")]:
        e = by[label]
        if not e or e["response"].get("status") != "completed":
            raise AssertionError("%s 没有正常完成：%r" % (label, e))
        if e["response"]["id"] != rid:
            raise AssertionError("%s 的响应 id 是 %s，应为 %s" % (label, e["response"]["id"], rid))
    text_of = lambda e: e["response"]["output"][0]["content"][0]["text"]
    if text_of(by["turn1"]) != reply_text(U1) or text_of(by["turn3"]) != REPLY_AFTER_TOOL:
        raise AssertionError("服务端的回答与客户端拼历史用的规则不一致")
    call = by["turn2"]["response"]["output"][0]
    if call["type"] != "custom_tool_call" or call["input"] != TOOL_ARGS or "metadata" not in call:
        raise AssertionError("turn2 应回服务端形态的 custom_tool_call：%r" % call)
    if by["drop"] is not None:
        raise AssertionError("断流那轮不该收到终态：%r" % (by["drop"],))
    return turns


def run_client(url, ca):
    turns = check(run_script(url, ca))
    print(json.dumps({
        "turns": [{"label": label,
                   "resp": e["response"]["id"] if e else None,
                   "status": e["response"].get("status") if e else None}
                  for label, e in turns],
    }, ensure_ascii=False))
    return turns


def self_test():
    """不经过 LIS：服务端跑在线程里，客户端连上去跑整段剧本"""
    holder, ready = {}, threading.Event()

    def serve():
        listener = socket.create_server(("127.0.0.1", 0), backlog=16)
        holder["port"] = listener.getsockname()[1]
        ready.set()
        counter, lock = [0], threading.Lock()
        while True:
            sock, _ = listener.accept()
            threading.Thread(target=serve_connection, args=(sock, counter, lock), daemon=True).start()

    threading.Thread(target=serve, daemon=True).start()
    if not ready.wait(5):
        raise AssertionError("mock 服务端没有起来")
    turns = check(run_script("ws://127.0.0.1:%d/v1/responses" % holder["port"], None))
    print("self-test ok: " + ", ".join(
        "%s=%s" % (label, e["response"]["id"] if e else "dropped") for label, e in turns))


def main():
    ap = argparse.ArgumentParser(description="OpenAI Responses WebSocket mock（100 号 C）")
    ap.add_argument("--server", action="store_true", help="当 mock 服务端")
    ap.add_argument("--client", action="store_true", help="当客户端跑三段连接剧本")
    ap.add_argument("--self-test", action="store_true", help="不经过 LIS 自检")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8791, help="服务端端口（0 = 随机）")
    ap.add_argument("--tls-cert", help="服务端 TLS 证书（PEM）")
    ap.add_argument("--tls-key", help="服务端 TLS 私钥（PEM）")
    ap.add_argument("--url", default="ws://127.0.0.1:8791/v1/responses")
    ap.add_argument("--ca", help="信任的 CA 证书（wss 用；不给则不校验）")
    a = ap.parse_args()
    if a.self_test:
        self_test()
    elif a.server:
        run_server(a.host, a.port, a.tls_cert, a.tls_key)
    elif a.client:
        run_client(a.url, a.ca)
    else:
        ap.print_help()


if __name__ == "__main__":
    main()
