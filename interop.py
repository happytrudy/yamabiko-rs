"""Exercise the release binary against the upstream Go interoperability fixture."""
import json
import os
import socket
import subprocess
import sys
import time
from contextlib import closing


def receive(sock, count):
    buf = bytearray()
    while len(buf) < count:
        chunk = sock.recv(count - len(buf))
        if not chunk:
            raise EOFError(f"received {len(buf)} of {count} bytes")
        buf.extend(chunk)
    return buf


def echo(proxy, address, protocol):
    # Use the Go fixture's own echo endpoint. Its IPv4-mapped IPv6 form
    # exercises the native stream path even on private test networks.
    host, port = address.split(":")
    host = "::ffff:" + host
    payload = bytes(range(256)) * 1024
    with socket.create_connection(proxy, timeout=10) as sock:
        if protocol == "SOCKS5":
            sock.sendall(b"\x05\x01\x00")
            assert receive(sock, 2) == b"\x05\x00"
            target = socket.inet_pton(socket.AF_INET6, host) + int(port).to_bytes(2, "big")
            sock.sendall(b"\x05\x01\x00\x04" + target)
            assert receive(sock, 10)[:2] == b"\x05\x00"
        else:
            authority = f"[{host}]:{port}"
            sock.sendall(f"CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n".encode())
            header = bytearray()
            while not header.endswith(b"\r\n\r\n"):
                header.extend(receive(sock, 1))
            assert header.startswith(b"HTTP/1.1 200"), header
        sock.sendall(payload)
        sock.shutdown(socket.SHUT_WR)
        assert receive(sock, len(payload)) == payload
        assert sock.recv(1) == b""
        print(protocol, "256 KiB round trip and half-close OK")


def run(ports):
    with closing(socket.socket()) as reserve:
        reserve.bind(("127.0.0.1", 0))
        proxy = reserve.getsockname()
    link = f"tsubasa://yamabiko-test-secret@127.0.0.1:{ports['udp_port']}?transport=udp&obfs=quic"
    config = f'nodes = ["{link}"]\nsocks-listen = "127.0.0.1:{proxy[1]}"\npaths=2\n[fec]\nenabled=true\n'
    with subprocess.Popen([sys.argv[1], "-config", "-", "-v"], stdin=subprocess.PIPE,
                          env={k:v for k,v in os.environ.items() if k != 'TSUBASA_PASSWORD'}) as client:
        try:
            client.stdin.write(config.encode())
            client.stdin.close()
            for _ in range(200):
                if client.poll() is not None:
                    raise RuntimeError("client stopped before listening")
                try:
                    socket.create_connection(proxy, timeout=1).close()
                    break
                except ConnectionRefusedError:
                    time.sleep(0.05)
            else:
                raise TimeoutError("client startup")
            for protocol in ("SOCKS5", "HTTP CONNECT"):
                echo(proxy, ports["tcp_echo_addr"], protocol)
        finally:
            client.terminate()
            try:
                client.wait(timeout=5)
            except subprocess.TimeoutExpired:
                client.kill()
                raise
        assert client.returncode == 0


if __name__ == "__main__":
    with subprocess.Popen(["target/interopserver"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as server:
        try:
            run(json.loads(server.stdout.readline()))
        finally:
            server.stdin.close()
