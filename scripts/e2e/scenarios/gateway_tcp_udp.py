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
        config.write_text(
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
                if ipv6
                else ""
            )
        )
        lib.start_process(
            [
                str(lib.GATEWAY_BIN),
                "--config",
                str(config),
                "--http-port",
                str(HTTP_PORT),
                "--https-port",
                str(HTTPS_PORT),
            ],
            "gateway-tcp-udp.log",
        )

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
    finally:
        stop.set()
        for thread in threads:
            thread.join(timeout=2)
        restore_hosts()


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
