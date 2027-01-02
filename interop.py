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


def associate(proxy, port=0, expected=0):
    control = socket.create_connection(proxy, timeout=5)
    control.sendall(b"\x05\x01\x00")
    assert receive(control, 2) == b"\x05\x00"
    control.sendall(b"\x05\x03\x00\x01" + bytes(4) + port.to_bytes(2, "big"))
    reply = receive(control, 10)
    assert reply[:4] == bytes([5, expected, 0, 1]), reply
    return control, (socket.inet_ntoa(reply[4:8]), int.from_bytes(reply[8:], "big"))


def udp_socket(ip="127.0.0.1"):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind((ip, 0))
    sock.settimeout(5)
    return sock


def expect_silence(sock):
    sock.settimeout(0.2)
    try:
        raise AssertionError(f"unexpected datagram {sock.recvfrom(128)}")
    except socket.timeout:
        pass
    finally:
        sock.settimeout(5)


def udp_test(proxy, ip):
    # The non-loopback destination exercises a real udp: stream on the Go server.
    with udp_socket(ip) as remote, udp_socket() as local, udp_socket() as client, udp_socket() as other:
        control, relay = associate(proxy)
        remote_ip, remote_port = remote.getsockname()
        target = b"\x00\x00\x00\x01" + socket.inet_aton(remote_ip) + remote_port.to_bytes(2, "big")
        domain = b"\x00\x00\x00\x03\x09localhost" + local.getsockname()[1].to_bytes(2, "big")
        with control:
            assert relay[0] == "127.0.0.1" and relay[1] != 0
            # A malformed packet must not claim the association's wildcard port.
            other.sendto(b"\x00\x00\x01" + domain[3:] + b"fragment", relay)
            query = bytes.fromhex("123401000001000000000000") + b"\x07example\x03org\x00\x00\x01\x00\x01"
            answer = bytes.fromhex("123481800001000100000000") + query[12:] + bytes.fromhex("c00c000100010000003c0004c0000201")
            client.sendto(target + query, relay)
            packet, peer = remote.recvfrom(2048)
            assert packet == query
            remote.sendto(answer, peer)
            assert client.recvfrom(2048) == (target + answer, relay)
            other.sendto(domain + b"wrong port", relay)
            client.sendto(b"\x00\x00\x01" + domain[3:] + b"fragment", relay)
            expect_silence(local)
            client.sendto(domain + b"local", relay)
            data, source = local.recvfrom(2048)
            assert data == b"local"
            local.sendto(b"localhost", source)
            assert client.recvfrom(2048) == (domain + b"localhost", relay)
            for i in range(16):
                data = bytes([i]) * (32 + i * 37)
                client.sendto(target + data, relay)
                assert remote.recvfrom(2048) == (data, peer), "UDP flow changed"
                remote.sendto(data, peer)
                assert client.recvfrom(2048) == (target + data, relay)
        # The relay must release its port when the TCP control channel closes.
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            for _ in range(100):
                try:
                    probe.bind(relay)
                    break
                except OSError:
                    time.sleep(0.02)
            else:
                raise AssertionError("UDP relay leaked after TCP close")
        control, relay = associate(proxy, client.getsockname()[1])
        with control:
            other.sendto(domain + b"wrong port", relay)
            expect_silence(local)
            client.sendto(domain + b"right port", relay)
            assert local.recv(1024) == b"right port"
    print("UDP ASSOCIATE: tunneled DNS fixture, 16 datagrams, multiple destinations, source pinning, FRAG and cleanup OK")


def run(ports, stream=True):
    with closing(socket.socket()) as reserve:
        reserve.bind(("127.0.0.1", 0))
        proxy = reserve.getsockname()
    link = f"tsubasa://yamabiko-test-secret@127.0.0.1:{ports['udp_port' if stream else 'no_stream_port']}?transport=udp&obfs=quic"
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
            if stream:
                udp_test(proxy, ports["tcp_echo_addr"].split(":")[0])
                for protocol in ("SOCKS5", "HTTP CONNECT"):
                    echo(proxy, ports["tcp_echo_addr"], protocol)
            else:
                control, _ = associate(proxy, expected=7)
                control.close()
                print("UDP ASSOCIATE: packet-only peer rejected with REP 0x07")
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
            ports = json.loads(server.stdout.readline())
            run(ports)
            run(ports, stream=False)
        finally:
            server.stdin.close()
