#!/usr/bin/env python3
"""AgyHub 泄漏复现/回归测试。

关键点（上一轮实验失败的教训）：
  1. POST 请求体必须 end_stream=True，否则服务端一直卡在 read_body，
     压根走不到 connect_upstream，测了个寂寞。
  2. 要真的走到「流式转发」分支：请求一条长驻流式接口，
     上游会先回响应头、然后长时间不推数据 —— 这正是泄漏的温床。
  3. 断开方式要模拟真实刷新：要么发 RST_STREAM，要么直接 close socket。

用法：
  python3 leaktest.py <host> <port> <token> [轮数]
输出：每轮前后的 fd 数、到上游的连接数。
"""
import ssl
import socket
import struct
import sys
import time

import h2.config
import h2.connection
import h2.events
import h2.errors

HOST = sys.argv[1] if len(sys.argv) > 1 else "127.0.0.1"
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 18898
TOKEN = sys.argv[3] if len(sys.argv) > 3 else ""
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 5
# 上游要求 CSRF token，不带的话立刻回 Grpc-Status:16 并关连接，
# 根本进不了「上游静默挂住」的泄漏场景 —— 这一步是测出泄漏的前提。
CSRF = sys.argv[5] if len(sys.argv) > 5 else ""
# 流式接口还要求 conversation id（空的话上游直接回 invalid_argument，不会挂住）。
CONV_ID = sys.argv[6] if len(sys.argv) > 6 else ""


def _varint(n):
    out = b""
    while True:
        b = n & 0x7F
        n >>= 7
        out += bytes([b | 0x80]) if n else bytes([b])
        if not n:
            return out


def grpc_frame(conv_id):
    """构造 StreamAgentStateUpdatesRequest 的最小 protobuf。"""
    if not conv_id:
        payload = b""
    else:
        c = conv_id.encode()
        payload = b"\x0a" + _varint(len(c)) + c  # field 1 = conversationId
    return b"\x00" + len(payload).to_bytes(4, "big") + payload

# 长驻流式接口：上游会回响应头然后长时间静默。
STREAM_PATH = "/exa.language_server_pb.LanguageServerService/StreamAgentStateUpdates"


def new_conn():
    ctx = ssl.create_default_context()
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    ctx.set_alpn_protocols(["h2"])
    sock = ctx.wrap_socket(
        socket.create_connection((HOST, PORT), timeout=10), server_hostname=HOST
    )
    assert sock.selected_alpn_protocol() == "h2", sock.selected_alpn_protocol()
    cfg = h2.config.H2Configuration(client_side=True, header_encoding="utf-8")
    c = h2.connection.H2Connection(config=cfg)
    c.initiate_connection()
    sock.sendall(c.data_to_send())
    return sock, c


def open_stream(sock, c, path=STREAM_PATH):
    sid = c.get_next_available_stream_id()
    hdrs = [
        (":method", "POST"),
        (":path", path),
        (":scheme", "https"),
        (":authority", f"{HOST}:{PORT}"),
        ("content-type", "application/grpc-web+proto"),
        ("x-grpc-web", "1"),
    ]
    if TOKEN:
        hdrs.append(("cookie", f"agygate={TOKEN}"))
    if CSRF:
        hdrs.append(("x-codeium-csrf-token", CSRF))
    c.send_headers(sid, hdrs)
    # ★ 关键：带 conversation id 的 gRPC 帧 + end_stream=True。
    # 不带 id 上游会立刻回 invalid_argument 并关连接，测不出泄漏。
    c.send_data(sid, grpc_frame(CONV_ID), end_stream=True)
    sock.sendall(c.data_to_send())
    return sid


def pump(sock, c, seconds):
    """读一会儿数据，让上游真正建立流。"""
    sock.settimeout(0.2)
    end = time.time() + seconds
    n = 0
    while time.time() < end:
        try:
            d = sock.recv(65535)
            if not d:
                break
            n += len(d)
            c.receive_data(d)
            out = c.data_to_send()
            if out:
                sock.sendall(out)
        except socket.timeout:
            continue
        except Exception:
            break
    return n


def main():
    print(f"目标 {HOST}:{PORT}，共 {ROUNDS} 轮")
    for i in range(ROUNDS):
        sock, c = new_conn()
        sid = open_stream(sock, c)
        n = pump(sock, c, 1.0)
        # 模拟浏览器刷新：RST_STREAM 取消所有流，然后立刻关连接
        try:
            c.reset_stream(sid, h2.errors.ErrorCodes.CANCEL)
            sock.sendall(c.data_to_send())
        except Exception:
            pass
        sock.close()
        print(f"  第 {i+1} 轮：收到 {n} 字节后 RST + 断开")
    print("完成。若修复有效，服务端 fd 应回落到基线。")


if __name__ == "__main__":
    main()
