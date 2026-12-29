#!/usr/bin/env python3
"""Scenario: the gateway routes by path prefix as well as by host, and a route for any
host reaches its backend. No cluster: the backends are servers on this host."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import gateway
import harness

CHALLENGE = "/.well-known/acme-challenge/"


def main() -> None:
    print("=== the gateway routes HTTP by path ===")
    gateway.start_echo("one", gateway.ECHO_PORT)
    gateway.start_echo("two", gateway.ECHO_PORT + 1)
    gateway.write_config(
        http=[
            gateway.http_route("paths.test", "one", gateway.ECHO_PORT),
            gateway.http_route("paths.test", "two", gateway.ECHO_PORT + 1, path="/api"),
            gateway.http_route("secure.test", "one", gateway.ECHO_PORT, tls=gateway.manual_tls()),
            gateway.http_route("*", "two", gateway.ECHO_PORT + 1, path=CHALLENGE),
        ]
    )
    gateway.start()

    def answered(host: str, path: str):
        """The backend that answered, and what it was asked for."""
        status, headers, body = gateway.request(host, path=path)
        if status != 200:
            harness.fail(f"{host}{path} returned {status}")
        asked = [
            line.split(": ", 1)[1]
            for line in body.decode().split("\n")
            if line.lower().startswith("x-request-path: ")
        ]
        return headers.get("x-backend"), asked[0]

    gateway.wait_status("paths.test", 200)
    if answered("paths.test", "/") != ("one", "/"):
        harness.fail("the host's own route did not answer /")
    if answered("paths.test", "/api") != ("two", "/api"):
        harness.fail("the path prefix did not reach its own backend")
    if answered("paths.test", "/api/x") != ("two", "/api/x"):
        harness.fail("a path below the prefix did not reach its backend, unchanged")
    if answered("paths.test", "/api?x=1") != ("two", "/api?x=1"):
        harness.fail("the query string was compared with the path, or dropped")
    if answered("paths.test", "/apix") != ("one", "/apix"):
        harness.fail("a path that merely starts with the prefix was taken by it")
    print("PASS: one host is routed by path prefix to two backends, the path kept whole")

    if answered("anything.test", CHALLENGE + "token") != ("two", CHALLENGE + "token"):
        harness.fail("the path for any host did not reach its backend")
    print("PASS: a route for any host reaches its backend")

    # secure.test has a certificate, so its own route would send this to HTTPS;
    # the longer path of the route for any host answers it on HTTP instead.
    if answered("secure.test", CHALLENGE + "token") != ("two", CHALLENGE + "token"):
        harness.fail("the challenge path of a domain with a certificate was not answered on HTTP")
    gateway.wait_status("secure.test", 301)
    print("PASS: the longer path answers on HTTP where the domain's own route redirects")

    gateway.wait_status("anything.test", 404)
    print("PASS: a path no route covers is still refused with 404")


if __name__ == "__main__":
    main()
