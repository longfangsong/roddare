#!/usr/bin/env python3
"""Scenario: the gateway forwards raw TCP, routes HostSNI with TLS termination
on one shared port, and forwards UDP by listening port."""

import socket
import ssl
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib

REPO = Path(__file__).resolve().parent.parent.parent.parent
FIXTURES = REPO / "crates" / "roddare-gateway" / "tests" / "fixtures"
HTTP_PORT = 18080
HTTPS_PORT = 18443
RAW_TCP_PORT = 15432
SNI_PORT = 18444
UDP_LISTEN_PORT = 15354
UDP_BACKEND_PORT = 15353
UDP_LISTEN_V6_PORT = 15356
UDP_BACKEND_V6_PORT = 15355
UDP_LISTEN_V4_PORT = 15357


def udp_echo(stop: threading.Event, family: int, host: str, port: int) -> None:
    server = socket.socket(family, socket.SOCK_DGRAM)
    server.bind((host, port))
    server.settimeout(0.2)
    try:
        while not stop.is_set():
            try:
                data, addr = server.recvfrom(65535)
            except socket.timeout:
                continue
            server.sendto(data, addr)
    finally:
        server.close()


def udp_answers(port: int) -> bool:
    """Whether one datagram to the gateway's UDP `port` comes back."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
        client.settimeout(1)
        client.sendto(b"ping", ("127.0.0.1", port))
        try:
            return client.recvfrom(1024)[0] == b"ping"
        except OSError:
            return False


def read_http_response(sock) -> bytes:
    chunks = []
    while True:
        data = sock.recv(4096)
        if not data:
            break
        chunks.append(data)
        if b"\r\n\r\n" in b"".join(chunks):
            break
    return b"".join(chunks)


def main() -> None:
    print("=== the gateway forwards raw TCP/UDP and routes HostSNI by TLS termination ===")
    if not lib.GATEWAY_BIN.exists():
        lib.fail(f"gateway binary missing at {lib.GATEWAY_BIN}; run cargo build --release -p roddare-gateway")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.roddare("service", "run", "web2", "--image", "httpd:alpine")
    lib.wait_service_state("web1", "running", 90)
    lib.wait_service_state("web2", "running", 90)
    lib.retry(30, "web1 has a network address", lambda: lib.instance_ipv4("web1"))
    lib.retry(30, "web2 has a network address", lambda: lib.instance_ipv4("web2"))

    hosts = {
        "web1.roddare": lib.instance_ipv4("web1"),
        "web2.roddare": lib.instance_ipv4("web2"),
        "udpecho.roddare": "127.0.0.1",
    }
    ipv6 = lib.ipv6_available()
    if ipv6:
        hosts["udpecho6.roddare"] = "::1"
        # On IPv4 only, though the name has both, as on a dual-stack Machine.
        hosts["udpecho4.roddare"] = ["::1", "127.0.0.1"]
    restore_hosts = lib.add_hosts(hosts)
    stop = threading.Event()
    threads = [
        threading.Thread(
            target=udp_echo,
            args=(stop, socket.AF_INET, "127.0.0.1", UDP_BACKEND_PORT),
            daemon=True,
        )
    ]
    if ipv6:
        threads.append(
            threading.Thread(
                target=udp_echo,
                args=(stop, socket.AF_INET6, "::1", UDP_BACKEND_V6_PORT),
                daemon=True,
            )
        )
    for thread in threads:
        thread.start()
    try:
        work = lib.WORK / "gateway-tcp-udp"
        work.mkdir(parents=True, exist_ok=True)
        config = work / "config.yaml"
        routes = (
            f"""tcp:
  routes:
    - listen: {RAW_TCP_PORT}
      service: web1
      port: 80
    - listen: {SNI_PORT}
      sni: sni.test
      service: web1
      port: 80
      tls:
        mode: manual
        cert: {FIXTURES / "localhost.crt"}
        key: {FIXTURES / "localhost.key"}
    - listen: {SNI_PORT}
      sni: sni2.test
      service: web2
      port: 80
      tls:
        mode: manual
        cert: {FIXTURES / "localhost.crt"}
        key: {FIXTURES / "localhost.key"}
udp:
  routes:
    - listen: {UDP_LISTEN_PORT}
      service: udpecho
      port: {UDP_BACKEND_PORT}
"""
            + (
                f"    - listen: {UDP_LISTEN_V6_PORT}\n"
                f"      service: udpecho6\n"
                f"      port: {UDP_BACKEND_V6_PORT}\n"
                f"    - listen: {UDP_LISTEN_V4_PORT}\n"
                f"      service: udpecho4\n"
                f"      port: {UDP_BACKEND_PORT}\n"
                if ipv6
                else ""
            )
        )
        config.write_text(routes)
        command = [
            str(lib.GATEWAY_BIN),
            "--config",
            str(config),
            "--http-port",
            str(HTTP_PORT),
            "--https-port",
            str(HTTPS_PORT),
        ]
        gateway = lib.start_process(command, "gateway-tcp-udp.log")

        # Raw TCP: wait until the backend answers an HTTP request over the
        # plain TCP route.
        lib.retry(
            30,
            "raw TCP route answers",
            lambda: b"HTTP/1.1 200" in raw_http(RAW_TCP_PORT, None, "web1"),
        )
        print("PASS: raw TCP traffic is forwarded by listening port")

        if ipv6:
            lib.retry(
                30,
                "raw TCP route answers over IPv6",
                lambda: b"HTTP/1.1 200" in raw_http(RAW_TCP_PORT, None, "web1", "::1"),
            )
            print("PASS: IPv6 clients reach raw TCP routes")
        else:
            print("SKIP: IPv6 loopback is not available on this host")

        body_sni = raw_http(SNI_PORT, "sni.test", "sni.test")
        body_sni2 = raw_http(SNI_PORT, "sni2.test", "sni2.test")
        if b"HTTP/1.1 200" not in body_sni or b"HTTP/1.1 200" not in body_sni2:
            lib.fail("HostSNI routes did not both answer")
        if body_sni == body_sni2:
            lib.fail("HostSNI routes reached the same backend; SNI did not select the route")
        print("PASS: two TLS TCP Services share one port and are routed by SNI with TLS terminated")

        # UDP: send a datagram through the gateway and expect the echo back.
        client = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        client.settimeout(5)
        try:
            client.sendto(b"ping", ("127.0.0.1", UDP_LISTEN_PORT))
            data, _ = client.recvfrom(1024)
        finally:
            client.close()
        if data != b"ping":
            lib.fail(f"UDP echo returned {data!r}")
        print("PASS: UDP traffic is forwarded by listening port")

        if ipv6:
            client = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
            client.settimeout(5)
            try:
                client.sendto(b"ping6", ("::1", UDP_LISTEN_PORT))
                data, _ = client.recvfrom(1024)
            finally:
                client.close()
            if data != b"ping6":
                lib.fail(f"IPv6 UDP echo returned {data!r}")
            print("PASS: IPv6 clients reach UDP routes")

            client = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            client.settimeout(5)
            try:
                client.sendto(b"ping-upstream6", ("127.0.0.1", UDP_LISTEN_V6_PORT))
                data, _ = client.recvfrom(1024)
            finally:
                client.close()
            if data != b"ping-upstream6":
                lib.fail(f"UDP echo via IPv6 upstream returned {data!r}")
            print("PASS: UDP forwards to IPv6 upstreams")

            # The first datagram may be lost to the address nobody listens on.
            lib.retry(5, "a UDP Service on IPv4 only answers", lambda: udp_answers(UDP_LISTEN_V4_PORT))
            for _ in range(5):
                if not udp_answers(UDP_LISTEN_V4_PORT):
                    lib.fail("the gateway went back to the address that refuses")
            print("PASS: UDP reaches a dual-stack Service that listens on IPv4 only")

        # Routes that go and come back, with a client still connected.
        connected = socket.create_connection(("127.0.0.1", RAW_TCP_PORT), timeout=5)
        connected.sendall(b"GET / HTTP/1.1\r\nHost: web1\r\n\r\n")
        read_http_response(connected)
        config.write_text("tcp:\n  routes: []\n")
        lib.retry(10, "the TCP route is gone", lambda: not accepts(RAW_TCP_PORT))
        config.write_text(routes)
        lib.retry(10, "the TCP route is back", lambda: accepts(RAW_TCP_PORT))
        lib.retry(5, "the UDP route is back", lambda: udp_answers(UDP_LISTEN_PORT))
        print("PASS: a removed route can be added again while an old connection is open")

        # A new gateway takes over the ports of one that died with clients connected.
        gateway.kill()
        gateway.wait()
        gateway = lib.start_process(command, "gateway-tcp-udp-restarted.log")
        lib.retry(5, "the gateway is back", lambda: accepts(RAW_TCP_PORT))
        connected.close()
        print("PASS: the gateway restarts while clients of the old one are connected")
    finally:
        stop.set()
        for thread in threads:
            thread.join(timeout=2)
        restore_hosts()


def accepts(port: int) -> bool:
    try:
        socket.create_connection(("127.0.0.1", port), timeout=2).close()
        return True
    except OSError:
        return False


def raw_http(port: int, sni, host: str, connect_host: str = "127.0.0.1") -> bytes:
    """Send one HTTP request to `port`, optionally through TLS with SNI."""
    sock = socket.create_connection((connect_host, port), timeout=5)
    try:
        if sni is not None:
            ctx = ssl._create_unverified_context()
            sock = ctx.wrap_socket(sock, server_hostname=sni)
        sock.sendall(
            f"GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode()
        )
        return read_http_response(sock)
    except (OSError, ssl.SSLError):
        return b""
    finally:
        try:
            sock.close()
        except OSError:
            pass


if __name__ == "__main__":
    main()
