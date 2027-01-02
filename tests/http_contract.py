"""Compare a fixed Go PanSou build and the Rust server without public upstream traffic."""

import argparse
import base64
from collections import Counter
import contextlib
import gzip
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlencode, urlsplit


@contextlib.contextmanager
def server(executable, overrides):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with tempfile.TemporaryDirectory() as directory:
        env = {
            "PATH": os.defpath,
            "PORT": str(port),
            "CACHE_ENABLED": "false",
            "CACHE_PATH": directory,
            "ENABLED_PLUGINS": "kkv",
            "TOKIO_WORKER_THREADS": "2",
            "PROXY": "http://127.0.0.1:1",
            "RUST_LOG": "error",
            **overrides,
        }
        env = {key: value for key, value in env.items() if value is not None}
        with tempfile.TemporaryFile() as log:
            process = subprocess.Popen([executable], cwd=directory, env=env, stdout=log, stderr=log)
            try:
                for _ in range(150):
                    if process.poll() is not None:
                        break
                    try:
                        if request(port, "GET", "/api/health")[0] == 200:
                            break
                    except OSError:
                        time.sleep(0.03)
                else:
                    raise RuntimeError(f"{executable} did not listen on port {port}")
                if process.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(log.read().decode(errors="replace"))
                yield port
            finally:
                if process.poll() is None:
                    process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def raw_request(port, method, path, body=None, headers=None):
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=10)) as conn:
        try:
            conn.request(method, path, body, headers or {})
        except BrokenPipeError:
            pass
        response = conn.getresponse()
        raw = response.read()
        fields = dict((key.lower(), value) for key, value in response.getheaders())
        return response.status, fields, raw


def request(port, method, path, body=None, headers=None):
    status, fields, raw = raw_request(port, method, path, body, headers)
    data = json.loads(raw) if raw and fields.get("content-type", "").startswith("application/json") else {}
    return status, fields, data


def compare(name, actual, expected):
    if actual != expected:
        raise AssertionError(f"{name}: expected {expected!r}, got {actual!r}")
    print(f"{name}: {actual!r}", flush=True)


def inbound_cases(go, rust):
    health = b"GET /api/health HTTP/1.1\r\nHost: localhost\r\n\r\n"
    partial_body = (b"POST /api/search HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
                    b"Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{")

    def until_closed(sock):
        received = bytearray()
        with contextlib.suppress(ConnectionResetError):
            while chunk := sock.recv(4096):
                received.extend(chunk)
        return bytes(received)

    class SlowShare(BaseHTTPRequestHandler):
        def do_GET(self):
            started.set()
            # Finish the upstream call after the server's write deadline.
            release.wait(timeout=1.4)
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_CONNECT(self):
            if self.path == "t.me:443":
                self.send_error(403)
                return
            self.do_GET()

        def log_message(self, *_args):
            pass

    for label, executable in (("Go", go), ("Rust", rust)):
        env = {"HTTP_MAX_CONNS": "1", "HTTP_READ_TIMEOUT": "1", "HTTP_IDLE_TIMEOUT": "2"}
        with server(executable, env) as port:
            with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=4)) as held:
                held.request("GET", "/api/health")
                with held.getresponse() as response:
                    assert response.status == 200
                    response.read()
                with socket.create_connection(("127.0.0.1", port), timeout=4) as queued:
                    queued.sendall(health)
                    queued.settimeout(0.15)
                    try:
                        data = queued.recv(1)
                    except socket.timeout:
                        pass
                    else:
                        raise AssertionError(f"{label} accepted above its connection limit: {data!r}")
                    held.close()
                    queued.settimeout(4)
                    with http.client.HTTPResponse(queued) as response:
                        response.begin()
                        compare(f"{label} connection permit released", response.status, 200)
                        response.read()
                    idle_since = time.monotonic()
                    assert until_closed(queued) == b""
                    elapsed = time.monotonic() - idle_since
                    assert 1.4 <= elapsed < 4, (label, "idle", elapsed)
            with socket.create_connection(("127.0.0.1", port), timeout=3) as slow:
                slow.sendall(health[:-2])
                began = time.monotonic()
                compare(f"{label} partial headers closed", until_closed(slow), b"")
                assert 0.65 <= time.monotonic() - began < 3
            with socket.create_connection(("127.0.0.1", port), timeout=3) as slow:
                slow.sendall(partial_body)
                began = time.monotonic()
                data = until_closed(slow)
                assert 0.65 <= time.monotonic() - began < 3
                compare(f"{label} partial body rejected", data.split(b" ", 2)[1:2], [b"400"])
            with socket.create_connection(("127.0.0.1", port), timeout=4) as pipelined:
                pipelined.sendall(health + health.replace(b"\r\n\r\n", b"\r\nConnection: close\r\n\r\n"))
                count = until_closed(pipelined).count(b"HTTP/1.1 200")
                compare(f"{label} HTTP/1 pipelined responses", count, 2)

        started = threading.Event()
        release = threading.Event()
        with ThreadingHTTPServer(("127.0.0.1", 0), SlowShare) as proxy:
            worker = threading.Thread(target=proxy.serve_forever)
            worker.start()
            try:
                env = {"HTTP_WRITE_TIMEOUT": "1", "PROXY": f"http://127.0.0.1:{proxy.server_port}"}
                with server(executable, env) as port:
                    body = json.dumps({"items": [{"disk_type": "uc", "url": "http://drive.uc.cn/s/slow"}]}).encode()
                    headers = (b"POST /api/check/links HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
                               b"Content-Type: application/json\r\nContent-Length: "
                               + str(len(body)).encode() + b"\r\n\r\n")
                    with socket.create_connection(("127.0.0.1", port), timeout=4) as waiting:
                        waiting.sendall(headers + body)
                        assert started.wait(timeout=2), f"{label} did not reach the fixture"
                        data = until_closed(waiting)
                        compare(f"{label} write deadline suppresses late response", data, b"")
            finally:
                release.set()
                proxy.shutdown()
                worker.join()


def health_cases(go, rust):
    cases = [
        ("unset plugin list", {"ENABLED_PLUGINS": None}, (False, True, ["tgsearchers7"], []), None),
        ("empty settings", {"CHANNELS": "", "ASYNC_PLUGIN_ENABLED": "", "AUTH_ENABLED": ""},
         (False, True, ["tgsearchers7"], ["kkv"]), None),
        ("csv channels", {"CHANNELS": " x, , y "}, (False, True, [" x", " ", " y "], ["kkv"]),
         (False, True, ["x", "y"], ["kkv"])),
        ("plugin list", {"ENABLED_PLUGINS": " kkv, ,missing,kkv "},
         (False, True, ["tgsearchers7"], ["kkv"]), None),
        ("explicit empty list", {"ENABLED_PLUGINS": ""}, (False, True, ["tgsearchers7"], []), None),
        ("plugin case", {"ENABLED_PLUGINS": "KKV"}, (False, True, ["tgsearchers7"], []),
         (False, True, ["tgsearchers7"], ["kkv"])),
        ("plugins disabled", {"ASYNC_PLUGIN_ENABLED": "0"}, (False, False, ["tgsearchers7"], []), None),
        ("plugins explicitly false", {"ASYNC_PLUGIN_ENABLED": "false"},
         (False, False, ["tgsearchers7"], []), None),
        ("case sensitive boolean", {"ASYNC_PLUGIN_ENABLED": "FALSE", "AUTH_ENABLED": "TRUE"},
         (False, True, ["tgsearchers7"], ["kkv"]), None),
        ("auth enabled", {"AUTH_ENABLED": "1", "AUTH_USERS": "alice:local-fixture"},
         (True, True, ["tgsearchers7"], ["kkv"]), None),
    ]
    for name, env, expected_go, expected_rust in cases:
        observed = []
        for executable in (go, rust):
            with server(executable, env) as port:
                code, _, health = request(port, "GET", "/api/health")
                assert code == 200 and health["channels_count"] == len(health["channels"]), health
                observed.append((health["auth_enabled"], health["plugins_enabled"],
                                 health["channels"], sorted(health.get("plugins") or [])))
        compare(name, observed, [expected_go, expected_rust or expected_go])


def api_cases(go, rust):
    search = "/api/search?src=plugin&plugins=missing&kw=demo"
    with server(go, {}) as go_port, server(rust, {}) as rust_port:
        def verify(name, method, path, codes, body=None, headers=None, empty_result=False):
            responses = [request(port, method, path, body, headers) for port in (go_port, rust_port)]
            compare(name, tuple(response[0] for response in responses), codes)
            for code, fields, data in responses:
                assert fields.get("access-control-allow-origin") == "*", fields
                if empty_result and code == 200:
                    assert data["code"] == 0 and data["data"]["total"] == 0, data

        verify("preflight", "OPTIONS", "/api/search", (204, 204), headers={
            "Origin": "https://example.org",
            "Access-Control-Request-Method": "POST",
            "Access-Control-Request-Headers": "authorization",
        })
        for query in ("", "&channels=x,,y", "&cloud_types=,quark,", "&conc=-2", "&conc=oops",
                      "&conc=2147483648", "&conc=9223372036854775808", "&filter=null", "&kw=other"):
            verify(f"GET {query}", "GET", search + query, (200, 200), empty_result=True)
        verify("invalid ext", "GET", search + "&ext=oops", (400, 400))
        for query in ("kw=", "kw=%20", "kw=x&src=unknown", "kw=x&src=plugin&res=invalid"):
            verify(f"GET {query}", "GET", f"/api/search?{query}&plugins=missing", (200, 400))
        for name, extra, code in (
            ("default", {}, 200), ("negative conc", {"conc": -3}, 200),
            ("null conc", {"conc": None}, 200), ("text conc", {"conc": "3"}, 400),
            ("conc overflow", {"conc": 9223372036854775808}, 400),
            ("nullable options", {"channels": None, "filter": None, "ext": None}, 200),
            ("512 channels", {"channels": ["a"] * 512}, 200),
            ("513 channels", {"channels": ["a"] * 513}, 400),
        ):
            body = json.dumps(dict(kw="demo", src="plugin", plugins=["missing"], **extra))
            verify(f"POST {name}", "POST", "/api/search", (code, code), body, empty_result=True)
        verify("over 1 MiB", "POST", "/api/search", (413, 413), "x" * 1048577)
        for name, items, codes in (
            ("empty check", [], (400, 400)),
            ("unsupported disk", [{"disk_type": "demo", "url": "https://example.org/x"}], (200, 200)),
            ("256 checks", [{"disk_type": "demo", "url": "https://example.org/x"}] * 256, (200, 200)),
            ("257 checks", [{"disk_type": "demo", "url": "https://example.org/x"}] * 257, (400, 400)),
            ("missing URL", [{"disk_type": "demo"}], (200, 400)),
        ):
            verify(name, "POST", "/api/check/links", codes, json.dumps({"items": items}),
                   {"Content-Type": "application/json"})


def search_result_cases(go, rust):
    fixture = json.loads((Path(__file__).parent / "fixtures" / "kkv_go.json").read_text())
    paths = Counter()
    lock = threading.Lock()

    class SearchProxy(BaseHTTPRequestHandler):
        def do_GET(self):
            target = urlsplit(self.path)
            query = parse_qs(target.query)
            with lock:
                paths[target.hostname, target.path, target.query] += 1
            if target.hostname != "kkv.q-23.cn" or target.path != "/":
                self.send_error(400)
                return
            if query == {"s": ["仙逆"]}:
                time.sleep(self.server.listing_delay)
                data = fixture["html"].encode()
            elif query == {"p": ["31"]}:
                data = fixture["detail"].encode()
            else:
                self.send_error(400)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                self.wfile.write(data)

        def log_message(self, *_args):
            pass

    def record_link(link):
        return link["type"], link["url"], link["password"]

    def get(port, **options):
        query = urlencode(dict(kw="仙逆", src="plugin", plugins="kkv", **options))
        return request(port, "GET", f"/api/search?{query}")

    def post(port, **options):
        body = json.dumps(dict(kw="仙逆", src="plugin", plugins=["kkv"], **options))
        return request(port, "POST", "/api/search", body)

    row, = fixture["results"]
    links = sorted(map(record_link, row["links"]))
    listing = ("kkv.q-23.cn", "/", urlencode({"s": "仙逆"}))
    with ThreadingHTTPServer(("127.0.0.1", 0), SearchProxy) as proxy:
        proxy.listing_delay = 0
        worker = threading.Thread(target=proxy.serve_forever)
        worker.start()
        try:
            for label, executable in (("Go", go), ("Rust", rust)):
                env = {"PROXY": f"http://127.0.0.1:{proxy.server_port}"}
                with server(executable, {**env, "CACHE_ENABLED": "true"}) as port:
                    for name, search, options, count, records, merged in (
                        ("default merge", get, {}, 3, [], links),
                        ("records", get, {"res": "results"}, 1, links, []),
                        ("all", post, {"res": "all", "channels": ["ignored"]}, 1, links, links),
                        ("filtered merge", get, {"res": "merged_by_type", "cloud_types": "quark"},
                         1, [], [link for link in links if link[0] == "quark"]),
                        ("positive filter", post, {"res": "all", "filter": {"include": ["合集"]}},
                         1, links, links),
                        ("negative filter", post, {"res": "all", "filter": {"exclude": ["合集"]}},
                         0, [], []),
                        ("refresh", get, {"res": "all", "refresh": "true"}, 1, links, links),
                    ):
                        with lock:
                            before = paths.copy()
                        status, _, response = search(port, **options)
                        with lock:
                            upstream = paths - before
                        if name in ("default merge", "refresh"):
                            compare(f"{label} search {name} upstream listing",
                                    upstream[listing], 1)
                        else:
                            compare(f"{label} search {name} upstream", upstream, Counter())
                        compare(f"{label} search {name} status", (status, response["code"]), (200, 0))
                        data = response["data"]
                        compare(f"{label} search {name} total", data["total"], count)
                        compare(f"{label} search {name} record fields",
                                [(r["unique_id"], r["title"], r["content"]) for r in data.get("results", [])],
                                [(row["unique_id"], row["title"], row["content"])] if records else [])
                        compare(f"{label} search {name} record links",
                                sorted(record_link(link) for r in data.get("results", []) for link in r["links"]),
                                records)
                        compare(f"{label} search {name} merged links",
                                sorted((kind, link["url"], link["password"])
                                       for kind, group in data.get("merged_by_type", {}).items() for link in group),
                                merged)
                with tempfile.TemporaryDirectory() as cache:
                    with server(executable, {**env, "CACHE_ENABLED": "0", "CACHE_PATH": cache}) as port:
                        for attempt in (1, 2):
                            with lock:
                                before = paths[listing]
                            status, _, result = get(port, res="all")
                            name = f"{label} search {attempt} with CACHE_ENABLED=0"
                            compare(name, (status, result["data"]["total"]), (200, 1))
                            # Go's per-plugin memory cache is independent of the main cache.
                            expected_requests = 0 if label == "Go" and attempt == 2 else 1
                            with lock:
                                compare(f"{name} upstream listing", paths[listing] - before, expected_requests)
                    files = sorted(str(p.relative_to(cache)) for p in Path(cache).rglob("*") if p.is_file())
                    compare(f"{label} files with CACHE_ENABLED=0", files,
                            ["adaptive_concurrency.json"] if label == "Go" else [])
            with tempfile.TemporaryDirectory() as cache:
                configurations = [(label, executable, {
                    "PROXY": f"http://127.0.0.1:{proxy.server_port}",
                    "CACHE_ENABLED": "1",
                    "CACHE_PATH": str(Path(cache) / label),
                    "CACHE_TTL": "1",
                }) for label, executable in (("Go", go), ("Rust", rust))]

                def verify_ttl(phase, expected_requests):
                    for label, executable, env in configurations:
                        with server(executable, env) as port:
                            with lock:
                                before = paths[listing]
                            status, _, result = get(port, res="all")
                            compare(f"{label} CACHE_TTL=1 {phase}", (status, result["data"]["total"]), (200, 1))
                            with lock:
                                compare(f"{label} CACHE_TTL=1 {phase} upstream listing",
                                        paths[listing] - before, expected_requests)

                verify_ttl("initial search", 1)
                wait_until = time.monotonic() + 62
                verify_ttl("restart before expiry", 0)
                time.sleep(max(0, wait_until - time.monotonic()))
                verify_ttl("restart after expiry", 1)
            proxy.listing_delay = 1.6
            for label, executable in (("Go", go), ("Rust", rust)):
                for name, window, per_plugin, batch, total in (
                    ("long window", "3", "5", "4", 1),
                    ("short window", "1", "5", "4", 0),
                    ("short plugin timeout", "3", "1", "4", 0),
                    ("short batch timeout", "3", "5", "1", 0),
                ):
                    with server(executable, {
                        "PROXY": f"http://127.0.0.1:{proxy.server_port}",
                        "ASYNC_RESPONSE_TIMEOUT": window,
                        "PLUGIN_TIMEOUT": per_plugin,
                        "PLUGIN_BATCH_TIMEOUT_SECONDS": batch,
                    }) as port:
                        status, _, result = get(port, res="all")
                        compare(f"{label} search {name}", (status, result["data"]["total"]), (200, total))
        finally:
            proxy.shutdown()
            worker.join()


def compression_cases(go, rust):
    headers = {"Accept-Encoding": "gzip"}
    path = "/api/search?src=plugin&plugins=missing&kw=demo"
    for label, setting, minimum, accepted, expected in (
        ("disabled", "false", "1", headers, None),
        ("enabled", "true", "1", headers, "gzip"),
        ("below minimum", "1", "65536", headers, None),
        ("without negotiation", "true", "1", {}, None),
    ):
        env = {"ENABLE_COMPRESSION": setting, "MIN_SIZE_TO_COMPRESS": minimum}
        for name, executable in (("Go", go), ("Rust", rust)):
            with server(executable, env) as port:
                code, fields, raw = raw_request(port, "GET", path, headers=accepted)
                encoding = fields.get("content-encoding")
                if name == "Go" and accepted and setting != "false":
                    # Gin has already written the headers and JSON before the middleware writes again.
                    decoder = json.JSONDecoder()
                    payload, end = decoder.raw_decode(raw.decode("latin-1"))
                    tail = raw[end:]
                    repeated = gzip.decompress(tail) if expected == "gzip" else tail
                    compare(f"Go compression {label} appends a second body",
                            (code, encoding, payload["data"]["total"], repeated == raw[:end]),
                            (200, None, 0, True))
                else:
                    payload = json.loads(gzip.decompress(raw) if encoding == "gzip" else raw)
                    compare(f"{name} compression {label}",
                            (code, encoding, payload["data"]["total"]), (200, expected, 0))


def auth_cases(go, rust):
    env = {
        "AUTH_ENABLED": "true",
        "AUTH_USERS": "alice:local-fixture",
        "AUTH_JWT_SECRET": "pansou-http-contract-test-key",
        "AUTH_TOKEN_EXPIRY": "1",
    }
    verify = "/api/auth/verify"
    with server(go, env) as go_port, server(rust, env) as rust_port:
        ports = {"Go": go_port, "Rust": rust_port}
        tokens = {}
        for name, port in ports.items():
            code, _, result = request(port, "POST", verify)
            compare(f"{name} anonymous verify", (code, result.get("code")),
                    (401, "AUTH_TOKEN_MISSING"))
            headers = {"Content-Type": "application/json"}
            body = json.dumps({"username": "alice", "password": "wrong"})
            compare(f"{name} invalid login", request(port, "POST", "/api/auth/login", body, headers)[0], 401)
            body = json.dumps({"username": "alice", "password": "local-fixture"})
            began = int(time.time())
            code, _, result = request(port, "POST", "/api/auth/login", body, headers)
            compare(f"{name} login", (code, result.get("username")), (200, "alice"))
            assert began + 3600 <= result["expires_at"] <= int(time.time()) + 3600
            tokens[name] = result["token"]

        for issuer, token in tokens.items():
            headers = {"Authorization": f"Bearer {token}"}
            for verifier, port in ports.items():
                code, _, result = request(port, "POST", verify, headers=headers)
                compare(f"{issuer} token accepted by {verifier}", (code, result),
                        (200, {"valid": True, "username": "alice"}))

    login = "/api/auth/login"
    headers = {"Content-Type": "application/json"}
    body = json.dumps({"username": "alice", "password": "local:fixture"})
    for value in ("", "invalid", "0", "-1"):
        overrides = {**env, "AUTH_TOKEN_EXPIRY": value,
                     "AUTH_USERS": "missing-colon, :bad,alice:old, alice : local:fixture "}
        for label, executable in (("Go", go), ("Rust", rust)):
            with server(executable, overrides) as port:
                began = int(time.time())
                code, _, result = request(port, "POST", login, body, headers)
                compare(f"{label} login with expiry {value!r}", (code, result.get("username")), (200, "alice"))
                assert began + 86400 <= result["expires_at"] <= int(time.time()) + 86400


def search_concurrency_cases(go, rust):
    fixtures = Path(__file__).parent / "fixtures"
    kkv = json.loads((fixtures / "kkv_go.json").read_text())
    lou1 = json.loads((fixtures / "lou1_go.json").read_text())["pages"]
    active = 0
    seen = []
    peak = 0
    gate = threading.Condition()
    wait_for_pair = True

    class Proxy(BaseHTTPRequestHandler):
        def do_GET(self):
            nonlocal active, peak
            target = urlsplit(self.path)
            query = parse_qs(target.query)
            if target.hostname == "kkv.q-23.cn" and target.path == "/":
                listing = query == {"s": ["仙逆"]}
                data = kkv["html"] if listing else kkv["detail"] if query == {"p": ["31"]} else None
            elif target.hostname == "www.1lou.me":
                listing = target.path == "/search/api/search.php" and query.get("q") == ["仙逆"]
                data = lou1.get(target.path)
            else:
                listing, data = False, None
            if data is None or (target.path == "/search/api/search.php" and not listing):
                self.send_error(400)
                return
            if listing:
                with gate:
                    active += 1
                    seen.append(target.hostname)
                    peak = max(peak, active)
                    if wait_for_pair:
                        gate.notify_all()
                        gate.wait_for(lambda: len(seen) == 2, timeout=0.5)
                    active -= 1
            body = data.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    def check_cache(port, plugins, listings, **options):
        with gate:
            seen.clear()
        body = json.dumps(dict(kw="仙逆", src="plugin", res="results", plugins=plugins, **options))
        code, _, response = request(port, "POST", "/api/search", body, {"Content-Type": "application/json"})
        data = response["data"]
        titles = {row["unique_id"].partition("-")[0]: row["title"] for row in data.get("results", [])}
        name = f"Rust plugin cache {plugins} {options}"
        compare(name, (code, data["total"], sorted(titles)), (200, len(plugins), sorted(plugins)))
        with gate:
            compare(f"{name} upstream listings", seen, listings)
        if not listings:
            compare(f"{name} state", data["sources"]["plugin"]["state"], "cached")
        return titles

    def check_combinations(port, hits, misses):
        code, _, health = request(port, "GET", "/api/health")
        combinations = health["resources"]["plugin_combinations"]
        compare("Rust plugin combination hits and misses",
                (code, combinations["hits"], combinations["misses"]), (200, hits, misses))

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
        worker = threading.Thread(target=proxy.serve_forever)
        worker.start()
        try:
            address = f"http://127.0.0.1:{proxy.server_port}"
            # Go's Lou1 constructs its transport before the application config is loaded.
            env = {"PROXY": address, "HTTP_PROXY": address,
                   "ENABLED_PLUGINS": "kkv,lou1", "ASYNC_RESPONSE_TIMEOUT": "4"}
            for concurrency, outbound, conc, go_peak, rust_peak in (
                (1, 8, None, 2, 1), (1, 8, 999, 2, 1),
                (8, 8, 1, 2, 2), (8, 1, 999, 1, 1),
            ):
                options = {**env, "CONCURRENCY": str(concurrency), "OUTBOUND_MAX_CONCURRENCY": str(outbound)}
                query = {"kw": "仙逆", "src": "plugin", "res": "results"}
                if conc is not None:
                    query["conc"] = conc
                for label, executable, expected in (("Go", go, go_peak), ("Rust", rust, rust_peak)):
                    with gate:
                        seen.clear()
                        peak = 0
                    with server(executable, options) as port:
                        code, _, data = request(port, "GET", "/api/search?" + urlencode(query))
                    with gate:
                        compare(f"{label} concurrency {concurrency}/{outbound}/{conc}",
                                (code, data["data"]["total"], sorted(seen), peak),
                                (200, 2, ["kkv.q-23.cn", "www.1lou.me"], expected))
            wait_for_pair = False
            both = ["kkv", "lou1"]
            with tempfile.TemporaryDirectory() as cache:
                options = {**env, "CACHE_ENABLED": "true", "CACHE_PATH": cache}
                with server(rust, options) as port:
                    check_cache(port, ["kkv"], ["kkv.q-23.cn"])
                    check_cache(port, both, ["www.1lou.me"])
                    check_combinations(port, hits=0, misses=1)
                    check_cache(port, ["lou1"], [])
                    check_cache(port, ["lou1", "kkv"], [], ext={"title_en": "Other", "request_id": 1})
                    check_combinations(port, hits=1, misses=1)
                    kkv["detail"] = kkv["detail"].replace("合集", "补档")
                    check_cache(port, ["kkv"], ["kkv.q-23.cn"], refresh=True)
                    combined = check_cache(port, both, [])
                    compare("Rust combined search uses refreshed KKV", combined["kkv"], "仙逆 & 补档")
                    check_combinations(port, hits=1, misses=2)
                with server(rust, options) as port:
                    compare("Rust restored plugin results", check_cache(port, both, []), combined)
                    check_combinations(port, hits=0, misses=1)
                    compare("Rust rebuilt plugin combination", check_cache(port, both, []), combined)
                    check_combinations(port, hits=1, misses=1)
        finally:
            proxy.shutdown()
            worker.join()


def woniu_account_id(user):
    return hashlib.sha256((user + "pansou_woniu_secret_2026").encode()).hexdigest()


def woniu_cases(go, rust):
    user = "fixture-account"
    root = "/woniu/"
    account_id = woniu_account_id(user)
    hashed = root + account_id
    original = "https://wn4k.com"
    replacement = "https://fixture.invalid"
    settings = {
        "AUTH_ENABLED": "1",
        "AUTH_USERS": "alice:local-fixture,bob:fixture",
        "AUTH_JWT_SECRET": "pansou-http-contract-test-key",
    }
    headers = {"Content-Type": "application/json"}
    login = json.dumps({"username": "alice", "password": "local-fixture"})

    def authenticate(port, credentials=login):
        code, _, data = request(port, "POST", "/api/auth/login", credentials, headers)
        compare("woniu contract login", code, 200)
        return {**headers, "Authorization": f"Bearer {data['token']}"}

    def manage(port, auth, action, path=hashed, **parameters):
        body = json.dumps(dict(action=action, **parameters))
        code, _, data = request(port, "POST", path, body, auth)
        compare(f"woniu {action} HTTP status", code, 200)
        return data

    for label, executable in (("Go", go), ("Rust", rust)):
        with server(executable, {**settings, "ENABLED_PLUGINS": "kkv"}) as port:
            auth = authenticate(port)
            for method in ("GET", "POST"):
                compare(f"{label} disabled woniu {method}", request(port, method, hashed, headers=auth)[0], 404)
        if label == "Rust":
            with server(rust, {"ENABLED_PLUGINS": "woniu", "ASYNC_PLUGIN_ENABLED": "0"}) as port:
                compare("Rust disabled plugins", request(port, "GET", hashed)[0], 404)
            with server(rust, {"ENABLED_PLUGINS": "woniu"}) as port:
                compare("Rust public woniu", request(port, "GET", hashed)[0], 200)
                compare("Rust public woniu status", manage(port, headers, "get_status")["success"], True)

        with tempfile.TemporaryDirectory() as cache:
            env = {**settings, "CACHE_PATH": cache, "ENABLED_PLUGINS": "woniu"}
            directory = Path(cache) / ("woniu_users" if label == "Go" else "accounts")
            account_file = directory / (f"{account_id}.json" if label == "Go" else f"woniu/{account_id}.json")

            def persisted_account():
                return json.loads(account_file.read_text())

            with server(executable, env) as port:
                for method in ("GET", "POST"):
                    code, _, data = request(port, method, hashed)
                    compare(f"{label} anonymous woniu {method}", (code, data["code"]),
                            (401, "AUTH_TOKEN_MISSING"))
                auth = authenticate(port)
                if label == "Rust":
                    bob = authenticate(port, json.dumps({"username": "bob", "password": "fixture"}))
                    compare("Rust ordinary user woniu GET", request(port, "GET", hashed, headers=bob)[0], 200)
                    compare("Rust ordinary user woniu POST", manage(port, bob, "get_config")["success"], True)
                    compare("Rust management cannot shadow health", request(port, "GET", "/api/health")[0], 200)
                    compare("Rust unmatched woniu path", request(port, "GET", root + user + "/child")[0], 404)
                    code, _, _ = request(port, "POST", hashed, "x" * 8193, auth)
                    compare("Rust woniu body limit", code, 413)
                code, fields, _ = request(port, "GET", root + user, headers=auth)
                compare(f"{label} woniu identifier redirect", (code, fields["location"]), (302, hashed))
                code, fields, data = request(port, "GET", hashed, headers=auth)
                compare(f"{label} woniu canonical identifier", (code, data),
                        (200, {"success": True, "data": {"hash": account_id}}))
                if label == "Rust":
                    compare("Rust woniu cache policy", fields.get("cache-control"), "no-store")
                compare(f"{label} woniu rejects malformed identifier", manage(port, auth, "get_status", root + user),
                        {"success": False, "message": "无效的hash参数", "data": None})
                compare(f"{label} woniu default configuration", manage(port, auth, "get_config")["data"],
                        {"base_url": original, "default_url": original})
                data = manage(port, auth, "update_config", base_url=" fixture.invalid/ ")
                compare(f"{label} woniu normalizes configuration", (data["success"], data["data"]),
                        (True, {"base_url": replacement}))
                compare(f"{label} woniu rejects empty configuration",
                        manage(port, auth, "update_config", base_url=" ")["success"], False)
                data = manage(port, auth, "get_status")["data"]
                compare(f"{label} woniu persists pending account",
                        (data["logged_in"], data["status"], data["account_count"]), (False, "pending", 0))
                compare(f"{label} woniu search requires an active session",
                        manage(port, auth, "test_search", keyword="fixture")["success"], False)
            previous = persisted_account()
            if label == "Rust":
                compare("Rust Woniu private directory", directory.stat().st_mode & 0o777, 0o700)
                for name in ("state.lock", "woniu/woniu_config.json", f"woniu/{account_id}.json"):
                    compare(f"Rust Woniu private file {name}", (directory / name).stat().st_mode & 0o777, 0o600)
            with server(executable, env) as port:
                auth = authenticate(port)
                compare(f"{label} woniu restores configuration", manage(port, auth, "get_config")["data"],
                        {"base_url": replacement, "default_url": original})
                data = manage(port, auth, "get_status")["data"]
                compare(f"{label} woniu restores pending account", (data["logged_in"], data["status"]), (False, "pending"))
                compare(f"{label} woniu preserves account creation time",
                        persisted_account()["created_at"], previous["created_at"])
                compare(f"{label} woniu removes a pending account", manage(port, auth, "logout")["success"], True)
                compare(f"{label} woniu removes the persisted account", account_file.exists(), False)
                if label == "Rust":
                    manage(port, auth, "update_config", base_url="https://second.invalid")
                    with server(rust, env) as other:
                        compare("Rust Woniu state lock excludes a second server",
                                request(other, "GET", hashed, headers=auth)[0], 404)
            if label == "Rust":
                current = directory / "woniu/woniu_config.json"
                latest = json.loads(current.read_text())
                current.unlink()
                config_file = directory / "woniu-config.json"
                config_file.write_text(json.dumps({"version": 2, "base_url": replacement}))
                backup_file = directory / "woniu-config.previous.json"
                backup_file.write_text(json.dumps({**latest, "base_url": replacement}))
                with server(rust, env) as port:
                    compare("Rust Woniu refuses to downgrade a newer schema", request(port, "GET", hashed)[0], 404)
                config_file.write_text("truncated")
                with server(rust, env) as port:
                    auth = authenticate(port)
                    compare("Rust Woniu recovers previous configuration", manage(port, auth, "get_config")["data"],
                            {"base_url": replacement, "default_url": original})
                current.write_text("truncated")
                with server(rust, env) as port:
                    compare("Rust Woniu with no readable state", request(port, "GET", hashed)[0], 404)


def woniu_session_cases(rust):
    calls = Counter()
    login_started = threading.Event()
    release_login = threading.Event()

    class Site(BaseHTTPRequestHandler):
        def reply(self, code, body=b"", **fields):
            self.send_response(code)
            for name, value in fields.items():
                self.send_header(name.replace("_", "-"), value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                self.wfile.write(body)

        def do_POST(self):
            if self.path != "/user/login.html":
                self.reply(404)
                return
            form = parse_qs(self.rfile.read(int(self.headers["Content-Length"])).decode())
            name = form.get("user_name", [""])[0]
            if form.get("user_pwd") != ["fixture-upstream-password"]:
                self.reply(200, b'{"code":1003}')
                return
            if name == "slow":
                login_started.set()
                release_login.wait(5)
            self.reply(200, b'{"code":1}', Set_Cookie=f"sid={name}; Path=/; Max-Age=600; HttpOnly")

        def do_GET(self):
            path = urlsplit(self.path).path
            value = self.headers.get("Cookie", "").removeprefix("sid=")
            calls[path, value] += 1
            if not value or (value == "expired" and path != "/user/index.html"):
                self.reply(307, Location="/user/login")
            elif path == "/user/index.html" and value == "redirect":
                self.reply(302, Location=f"http://localhost:{self.server.server_port}/must-not-follow")
            elif path in ("/user/index.html", "/user/logout.html"):
                self.reply(200, b"signed in")
            elif path == "/vodsearch/-------------/":
                if parse_qs(urlsplit(self.path).query).get("wd") == ["Slow Fixture"]:
                    time.sleep(1.2)
                    self.reply(200, b'<a class="video-card" href="/voddetail/123/" title="Slow Fixture"></a>')
                    return
                self.reply(200, b'<a class="video-card" href="/voddetail/123/" title="Fixture Show"></a>')
            elif path == "/voddetail/123/":
                self.reply(200, f'<div class="pan-link-item"><a class="pan-link-btn" '
                                f'href="https://pan.quark.cn/s/{value}?pwd=a123">Open</a></div>'.encode())
            else:
                self.reply(404)

        def log_message(self, *_):
            pass

    def token(port, user):
        headers = {"Content-Type": "application/json"}
        code, _, data = request(port, "POST", "/api/auth/login",
                                json.dumps(dict(username=user, password="fixture")), headers)
        compare("Rust Woniu API authentication", code, 200)
        return {**headers, "Authorization": f"Bearer {data['token']}"}

    def manage(port, headers, action, account="one", **data):
        account_id = woniu_account_id(account)
        code, _, response = request(port, "POST", "/woniu/" + account_id,
                                    json.dumps(dict(action=action, **data)), headers)
        compare(f"Rust Woniu session {action} HTTP", code, 200)
        return response

    def login(port, headers, account, username, password="fixture-upstream-password"):
        return manage(port, headers, "login", account, username=username, password=password)["success"]

    def search(port, headers, method="GET"):
        params = dict(kw="Fixture", src="plugin", plugins="woniu", res="results")
        if method == "POST":
            params["plugins"] = ["woniu"]
            result = request(port, method, "/api/search", json.dumps(params), headers)
        else:
            result = request(port, method, "/api/search?" + urlencode(params), headers=headers)
        code, fields, data = result
        compare("Rust Woniu search HTTP", code, 200)
        compare("Rust Woniu search cache policy", fields.get("cache-control"), "private, no-store")
        return [(link["url"], link["password"])
                for record in data["data"].get("results", []) for link in record["links"]]

    with ThreadingHTTPServer(("127.0.0.1", 0), Site) as site, tempfile.TemporaryDirectory() as cache:
        worker = threading.Thread(target=site.serve_forever, daemon=True)
        worker.start()
        try:
            base = f"http://127.0.0.1:{site.server_port}"
            settings = {"CACHE_PATH": cache, "CACHE_ENABLED": "1", "PROXY": "",
                        "ASYNC_RESPONSE_TIMEOUT": "1",
                        "ENABLED_PLUGINS": "woniu", "AUTH_ENABLED": "1", "AUTH_USERS": "admin:fixture,guest:fixture"}
            directory = Path(cache) / "accounts"
            account_id = woniu_account_id("one")
            account_file = directory / "woniu" / f"{account_id}.json"
            config_file = directory / "woniu/woniu_config.json"
            state_file = directory / "woniu/state.json"
            with server(rust, settings) as port:
                admin, guest = token(port, "admin"), token(port, "guest")
                compare("Rust Woniu health lists enabled source", request(port, "GET", "/api/health")[2]["plugins"], ["woniu"])
                compare("Rust Woniu local fixture configuration", manage(port, admin, "update_config", base_url=base)["success"], True)
                compare("Rust Woniu rejected credentials", login(port, admin, "one", "first", "invalid"), False)
                compare("Rust Woniu refuses cross-origin verification redirect", login(port, admin, "one", "redirect"), False)
                compare("Rust Woniu cross-origin request count", sum(n for (path, _), n in calls.items() if path == "/must-not-follow"), 0)
                compare("Rust Woniu valid credentials", login(port, admin, "one", "first"), True)
                expected = [("https://pan.quark.cn/s/first?pwd=a123", "a123")]
                compare("Rust Woniu authenticated search", search(port, admin), expected)
                compare("Rust Woniu ordinary user search", search(port, guest, "POST"), expected)
                compare("Rust Woniu management search requires matching account",
                        manage(port, admin, "test_search", "two", keyword="Fixture")["success"], False)
                compare("Rust Woniu second session", login(port, admin, "two", "second"), True)
                data = manage(port, admin, "test_search", "two", keyword="Fixture")["data"]
                compare("Rust Woniu management search uses matching account",
                        (data["total_links"], data["results"][0]["links"][0]["url"]),
                        (1, "https://pan.quark.cn/s/second?pwd=a123"))
                data = manage(port, admin, "test_search", "two", keyword="Slow Fixture")["data"]
                compare("Rust Woniu management search waits past the normal response window", data["total_links"], 1)
                compare("Rust Woniu removes second session", manage(port, admin, "logout", "two")["success"], True)
                compare("Rust Woniu replaces session", login(port, admin, "one", "next"), True)
                compare("Rust Woniu re-login cache isolation", search(port, admin, "POST"),
                        [("https://pan.quark.cn/s/next?pwd=a123", "a123")])
            compare("Rust Woniu never persists login password", b"fixture-upstream-password" in account_file.read_bytes(), False)
            compare("Rust Woniu account file mode", account_file.stat().st_mode & 0o777, 0o600)
            databases = list((Path(cache) / "search").glob("search*.redb"))
            compare("Rust Woniu search cache files exist", bool(databases), True)
            compare("Rust Woniu search cache file modes", {path.stat().st_mode & 0o777 for path in databases}, {0o600})
            legacy = Path(cache) / "woniu-rust-v1"
            saved_site = json.loads(config_file.read_text())
            saved_account = json.loads(account_file.read_text())
            state_file.write_text(json.dumps({"site": saved_site, "accounts": {account_id: saved_account}}))
            config_file.unlink()
            account_file.unlink()
            directory.rename(Path(cache) / "accounts-rust-v1")
            with server(rust, settings) as port:
                admin = token(port, "admin")
                compare("Rust Woniu splits aggregate state", state_file.exists(), False)
                compare("Rust Woniu preserves migrated account",
                        json.loads(account_file.read_text()) == saved_account, True)
                compare("Rust Woniu restores aggregate session", manage(port, admin, "get_status")["data"]["logged_in"], True)
            legacy.mkdir(mode=0o700)
            config_file.rename(legacy / "config.json")
            account_file.rename(legacy / f"{account_id}.json")
            (directory / "qqpd.json").write_text("null")
            native_id = "a" * 64
            targets = [str(value) for value in range(1000, 1064)]
            for plugin in ("weibo", "qqpd"):
                record = dict(credentials={"cookie": "p_skey=test; SUB=test"}, targets=targets,
                              display="fixture", login_time=int(time.time()))
                (directory / f"{plugin}-{native_id}.json").write_text(json.dumps(record))
            before = calls["/voddetail/123/", "next"]
            with server(rust, {**settings, "ENABLED_PLUGINS": "woniu,qqpd,weibo"}) as port:
                admin = token(port, "admin")
                compare("Rust Woniu removed the migrated directory", legacy.exists(), False)
                compare("Rust Woniu uses per-account state", account_file.exists(), True)
                compare("Rust QQPD retains logged out fallback credentials",
                        (directory / "qqpd/credentials.json").read_text(), "null")
                for plugin, field in (("weibo", "user_ids"), ("qqpd", "channels")):
                    code, _, data = request(port, "POST", f"/{plugin}/{native_id}",
                                            '{"action":"get_status"}', admin)
                    compare(f"Rust {plugin} migrated native account", (code, data["data"]["logged_in"],
                            data["data"][field] == targets), (200, True, True))
                    compare(f"Rust {plugin} removed legacy record",
                            (directory / f"{plugin}-{native_id}.json").exists(), False)
                compare("Rust Woniu restores session after restart", search(port, admin),
                        [("https://pan.quark.cn/s/next?pwd=a123", "a123")])
                compare("Rust Woniu restarts with a cold search cache", calls["/voddetail/123/", "next"], before + 1)
                result = []
                slow = threading.Thread(target=lambda: result.append(login(port, admin, "one", "slow")))
                slow.start()
                try:
                    compare("Rust Woniu concurrent login reaches upstream", login_started.wait(5), True)
                    for url in (base + "/alternate", base):
                        compare("Rust Woniu switch site generation", manage(port, admin, "update_config", base_url=url)["success"], True)
                finally:
                    release_login.set()
                    slow.join()
                compare("Rust Woniu rejects obsolete concurrent login", result, [False])
                compare("Rust Woniu switch back does not restore old session", search(port, admin), [])
                compare("Rust Woniu upstream-revoked session setup", login(port, admin, "one", "expired"), True)
                data = manage(port, admin, "test_search", keyword="Fixture")
                compare("Rust Woniu redirected session is unusable", data["success"], False)
                compare("Rust Woniu revoked account state", manage(port, admin, "get_status")["data"]["status"], "expired")
            with server(rust, settings) as port:
                admin = token(port, "admin")
                compare("Rust Woniu restart keeps invalidation", search(port, admin), [])
                compare("Rust Woniu login before local logout", login(port, admin, "one", "logout"), True)
                compare("Rust Woniu local logout", manage(port, admin, "logout")["success"], True)
                compare("Rust Woniu remote logout attempt", calls["/user/logout.html", "logout"], 1)
                compare("Rust Woniu logout drops account", account_file.exists(), False)
                compare("Rust Woniu logout blocks search", search(port, admin), [])
                compare("Rust Woniu login before expiry fixture", login(port, admin, "one", "local-expiry"), True)
                compare("Rust Woniu cache before expiry fixture", bool(search(port, admin)), True)
            saved = json.loads(account_file.read_text())
            saved["session"]["status"]["expires_at"] = 0
            account_file.write_text(json.dumps(saved))
            with server(rust, settings) as port:
                admin = token(port, "admin")
                compare("Rust Woniu expired cookie cannot reuse cached search", search(port, admin), [])
                compare("Rust Woniu local expiry status", manage(port, admin, "get_status")["data"]["status"], "expired")
        finally:
            site.shutdown()
            worker.join()


class UCProxy(BaseHTTPRequestHandler):
    # Go checks the share page. Rust uses an HTTPS API even for HTTP links.
    def do_CONNECT(self):
        if self.path != "t.me:443":
            self.server.connects.append(self.path)
        self.send_error(403)

    def log_message(self, *_args):
        pass


def check_cases(go, rust):
    limit = 1 << 20
    boundary_body = "a" * (limit - len("分享文件".encode())) + "分享文件"
    fixtures = {
        "valid": (200, "分享文件", "ok"),
        "locked": (200, "请输入提取码后查看分享文件", "locked"),
        "removed": (200, "分享已过期，请输入提取码", "bad"),
        "missing": (404, "分享文件", "bad"),
        "unknown": (200, "服务维护中", "uncertain"),
        "empty": (204, "", "uncertain"),
        "forbidden": (403, "无法访问此分享文件", "ok"),
        "upstream-error": (503, "分享文件已删除", "bad"),
        "exact-limit": (200, boundary_body, "ok"),
        "over-limit": (200, boundary_body + "a", "ok"),
        "over-limit-chunked": (200, boundary_body + "a", "ok"),
    }

    class Proxy(UCProxy):
        def do_GET(self):
            target = urlsplit(self.path)
            name = target.path.removeprefix("/s/")
            fixture = fixtures.get(name)
            if target.hostname != "drive.uc.cn" or fixture is None:
                self.send_error(400)
                return
            status, body, _ = fixture
            data = body.encode()
            self.send_response(status)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                if name.endswith("-chunked"):
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    for offset in range(0, len(data), 65536):
                        chunk = data[offset:offset + 65536]
                        self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
                    self.wfile.write(b"0\r\n\r\n")
                else:
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
        proxy.connects = []
        worker = threading.Thread(target=proxy.serve_forever)
        worker.start()
        try:
            urls = [f"http://drive.uc.cn/s/{name}?z=2&a=1#ignored" for name in fixtures]
            items = [{"disk_type": "uc", "url": url, "password": "1234"} for url in urls]
            headers = {"Content-Type": "application/json"}
            payload = json.dumps({"items": items})
            for label, executable in (("Go", go), ("Rust", rust)):
                with server(executable, {"PROXY": f"http://127.0.0.1:{proxy.server_port}"}) as port:
                    code, _, response = request(port, "POST", "/api/check/links", payload, headers)
                    compare(f"{label} UC fixture HTTP status", code, 200)
                    rows = response["results"]
                    compare(f"{label} UC result order, status and normalization",
                            [(row["url"], row["state"], row["normalized_url"], row["cache_hit"])
                             for row in rows],
                            [(url, fixture[2] if label == "Go" else "uncertain", url.split("?")[0] + "?a=1&pwd=1234&z=2", False)
                             for url, fixture in zip(urls, fixtures.values())])
            compare("Rust checks UC via the HTTPS API", proxy.connects, ["pc-api.uc.cn:443"] * len(items))
        finally:
            proxy.shutdown()
            worker.join()


def check_proxy_cases(go, rust):
    class ValidShare(UCProxy):
        body = "分享文件"

        def do_GET(self):
            data = self.body.encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    class RemovedShare(ValidShare):
        body = "分享已删除"

    with (ThreadingHTTPServer(("127.0.0.1", 0), ValidShare) as valid,
          ThreadingHTTPServer(("127.0.0.1", 0), RemovedShare) as removed):
        threads = []
        for upstream in (valid, removed):
            upstream.connects = []
            worker = threading.Thread(target=upstream.serve_forever)
            worker.start()
            threads.append(worker)
        good = f"http://127.0.0.1:{valid.server_port}"
        bad = f"http://127.0.0.1:{removed.server_port}"
        share = "http://drive.uc.cn/s/fixture"

        def check(port, url=share, disk_type="uc", **proxy):
            payload = json.dumps({"items": [{"disk_type": disk_type, "url": url}], **proxy})
            status, _, response = request(port, "POST", "/api/check/links", payload,
                                          {"Content-Type": "application/json"})
            assert status == 200, response
            row = response["results"][0]
            return row["state"], row["cache_hit"]

        def route(port, name, expected, url=share, cached=False, **proxy):
            valid.connects.clear()
            removed.connects.clear()
            result = check(port, url, **proxy)
            if label == "Go":
                compare(f"Go {name}", result, ("ok" if expected is valid else "bad", cached))
                return
            compare(f"Rust {name}", result, ("uncertain", False))
            compare(f"Rust {name} CONNECT", (valid.connects, removed.connects),
                    tuple(["pc-api.uc.cn:443"] if target is expected else [] for target in (valid, removed)))

        try:
            for label, executable in (("Go", go), ("Rust", rust)):
                for key in ("PROXY", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy",
                            "ALL_PROXY", "all_proxy"):
                    with server(executable, {"PROXY": "", key: f" {good} "}) as port:
                        route(port, f"check reads {key}", valid)
                env = {"PROXY": good, "HTTPS_PROXY": bad, "NO_PROXY": "127.0.0.1", "no_proxy": "*"}
                # Only the Go page fetch targets the loopback host directly.
                direct = valid if label == "Go" else removed
                with server(executable, env) as port:
                    route(port, "PROXY wins over HTTPS_PROXY", valid)
                    if label == "Go":
                        route(port, "proxy_url wins over proxy", removed, proxy=good, proxy_url=bad)
                        route(port, "proxy alias", removed, cached=True, proxy=bad)
                        route(port, "NO_PROXY applies to the destination", direct, good + "/s/direct", proxy_url=bad)
                    else:
                        for field in ("proxy", "proxy_url"):
                            body = json.dumps({"items": [{"disk_type": "uc", "url": share}], field: bad})
                            for path in ("/api/check/links", "/api/check/status"):
                                status, _, _ = request(port, "POST", path, body, {"Content-Type": "application/json"})
                                compare(f"Rust {path} rejects local {field}", status, 400)
                with server(executable, {"PROXY": bad, "NO_PROXY": " ", "no_proxy": "127.0.0.1"}) as port:
                    route(port, "lowercase no_proxy", direct, good + "/s/direct")

            # A rejected tunnel is transient. Use a stable result to verify disk cache isolation.
            with tempfile.TemporaryDirectory() as directory:
                for proxy, cached in ((good, False), (bad, False), (good, True)):
                    with server(rust, {"PROXY": proxy, "CACHE_ENABLED": "true", "CACHE_PATH": directory}) as port:
                        compare("Rust default proxy scope across restarts", check(port, disk_type="unsupported"),
                                ("unsupported", cached))
        finally:
            for upstream, worker in zip((valid, removed), threads):
                upstream.shutdown()
                worker.join()


def check_https_cases(go, rust):
    fixture_dir = Path(__file__).parent / "fixtures"
    cases = [case for name in ("check_protocols_go.json", "check_protocols_multistep_go.json",
                               "check_protocols_xunlei_mobile_go.json")
             for case in json.loads((fixture_dir / name).read_text())["cases"]]
    fixtures = {case["name"]: case for case in cases}
    share_urls = {
        "tianyi": "https://cloud.189.cn/t/",
        "115": "https://115cdn.com/s/",
        "aliyun": "https://www.alipan.com/s/",
        "123": "https://www.123pan.com/s/",
        "quark": "https://pan.quark.cn/s/",
        "baidu": "https://pan.baidu.com/s/1",
    }
    routes = {
        ("cloud.189.cn", "/api/open/share/getShareInfoByCodeV2.action"): ("tianyi", "share"),
        ("115cdn.com", "/webapi/share/snap"): ("115", "share"),
        ("api.aliyundrive.com", "/adrive/v3/share_link/get_share_by_anonymous"): ("aliyun", "share"),
        ("www.123pan.com", "/api/share/info"): ("123", "share"),
        ("api.123pan.cn", "/api/share/info"): ("123", "share"),
        ("drive-h.quark.cn", "/1/clouddrive/share/sharepage/token"): ("quark", "token"),
        ("drive-pc.quark.cn", "/1/clouddrive/share/sharepage/detail"): ("quark", "detail"),
        ("pan.baidu.com", "/share/verify"): ("baidu", "verify"),
        ("pan.baidu.com", "/share/list"): ("baidu", "list"),
        ("xluser-ssl.xunlei.com", "/v1/shield/captcha/init"): ("xunlei", "captcha"),
        ("api-pan.xunlei.com", "/drive/v1/share"): ("xunlei", "share"),
        ("share-kd-njs.yun.139.com", "/yun-share/richlifeApp/devapp/IOutLink/getOutLinkInfoV6"): ("mobile", "share"),
    }
    hosts = sorted({host for host, _ in routes})
    password = "2+68"
    legacy_password = "2468"
    token = "fixture+/="
    cookie = "fixture%2B%2F%3D"
    accept = "application/json, text/plain, */*"

    def share_url(case):
        return case.get("url") or share_urls[case["disk"]] + case["name"]

    def expected_url(case, label="Go"):
        if label == "Rust" and "rust_normalized_url" in case:
            return case["rust_normalized_url"]
        return case.get("normalized_url", share_url(case))

    def mobile_request(body):
        encrypted = base64.b64decode(json.loads(body), validate=True)
        # Decode the fixture request with OpenSSL to verify client interoperability.
        key = b"PVGDwmcvfs1uV3d1".hex()
        result = subprocess.run(["openssl", "enc", "-d", "-aes-128-cbc", "-K", key,
                                 "-iv", encrypted[:16].hex()], input=encrypted[16:],
                                check=True, capture_output=True)
        return json.loads(result.stdout)

    class Proxy(BaseHTTPRequestHandler):
        def reject(self, reason):
            with lock:
                rejected.append((self.command, self.headers.get("Host"), self.path, reason))
            self.send_error(400)

        def do_CONNECT(self):
            if self.path == "t.me:443":
                self.send_error(403)
                return
            if self.path not in (f"{host}:443" for host in hosts):
                self.reject("unexpected CONNECT target")
                return
            self.send_response(200, "Connection established")
            self.end_headers()
            with tls.wrap_socket(self.connection, server_side=True) as upstream:
                Proxy(upstream, self.client_address, self.server)

        def do_GET(self):
            self.respond("GET")

        def do_POST(self):
            self.respond("POST")

        def respond(self, method):
            host = self.headers.get("Host")
            target = urlsplit(self.path)
            query = parse_qs(target.query, keep_blank_values=True)
            route = routes.get((host, target.path))
            if route is None:
                self.reject("unexpected route")
                return
            disk, step = route
            if disk == "tianyi":
                name = query.get("shareCode", [""])[0].removesuffix(f"（访问码：{legacy_password}）")
                correct = (method == "GET" and query.get("shareCode") == [f"{name}（访问码：{legacy_password}）"]
                           and bool(query.get("noCache", [""])[0])
                           and self.headers.get("Sign-Type") == "1"
                           and self.headers.get("Referer") == f"https://{host}/t/{name}")
            elif disk == "115":
                name = query.get("share_code", [""])[0]
                correct = (method == "GET"
                           and query == {"share_code": [name], "offset": ["0"], "limit": ["20"],
                                     "receive_code": [legacy_password], "cid": [""]}
                           and self.headers.get("X-Requested-With") == "XMLHttpRequest"
                           and self.headers.get("Sec-CH-UA", "").startswith('"Chromium"')
                           and self.headers.get("Referer") == f"https://{host}/s/{name}?password={legacy_password}&")
            elif disk == "123":
                name = query.get("shareKey", [""])[0]
                correct = method == "GET" and query == {"shareKey": [name]}
            elif disk == "aliyun":
                name = query.get("share_id", [""])[0]
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                correct = (method == "POST" and query == {"share_id": [name]}
                           and json.loads(body or b"null") == {"share_id": name}
                           and self.headers.get("Content-Type") == "application/json"
                           and self.headers.get("Origin") == "https://www.alipan.com"
                           and self.headers.get("Referer") == "https://www.alipan.com/"
                           and self.headers.get("X-Canary") == "client=web,app=share,version=v2.3.1")
            elif disk == "quark":
                if step == "token":
                    body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    data = json.loads(body or b"{}")
                    name = data.get("pwd_id", "")
                    correct = (method == "POST" and not query
                               and self.headers.get("Content-Type") == "application/json"
                               and data == {"pwd_id": name, "passcode": password,
                                            "support_visit_limit_private_share": True})
                else:
                    name = query.get("pwd_id", [""])[0]
                    expected_query = {"pwd_id": [name], "stoken": [token], "ver": ["2"], "pr": ["ucpro"]}
                    if label == "Rust":
                        expected_query["_fetch_share"] = ["1"]
                    correct = (method == "GET" and self.headers.get("Accept") == accept
                               and self.headers.get("Cache-Control") == "no-cache"
                               and query == expected_query)
                correct = (correct and self.headers.get("Origin") == "https://pan.quark.cn"
                           and self.headers.get("Referer") == "https://pan.quark.cn/")
            elif disk == "baidu":
                if step == "verify":
                    short_url = query.get("surl", [""])[0]
                    name = "baiduInit" if label == "Rust" and short_url == "1baiduInit" else short_url
                    body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    correct = (method == "POST" and query == {"surl": [short_url], "pwd": [password]}
                               and self.headers.get("Content-Type") == "application/x-www-form-urlencoded"
                               and parse_qs(body.decode(), keep_blank_values=True)
                               == {"pwd": [password], "vcode": [""], "vcode_str": [""]})
                else:
                    short_url = query.get("shorturl", [""])[0]
                    name = "baiduInit" if label == "Rust" and short_url == "1baiduInit" else short_url
                    case = fixtures.get(name, {})
                    expected_cookie = f"BDCLND={cookie}" if case.get("cookie") else None
                    correct = (method == "GET" and self.headers.get("Accept") == accept
                               and self.headers.get("Cookie") == expected_cookie
                               and query == {"web": ["1"], "page": ["1"], "num": ["20"], "order": ["time"],
                                             "desc": ["1"], "showempty": ["0"], "shorturl": [short_url],
                                             "root": ["1"], "clienttype": ["0"]})
                correct = (correct and name in fixtures
                           and self.headers.get("Referer") == expected_url(fixtures[name], label))
            elif disk == "xunlei":
                # The token request has no share ID. Each Xunlei case runs in isolation.
                case = individual_case
                name = case["name"]
                client_id = "ZUBzD9J_XPXfn7f7"
                device_id = "5505bd0cab8c9469b98e5891d9fb3e0d"
                correct = (self.headers.get("X-Client-Id") == client_id
                           and self.headers.get("X-Device-Id") == device_id
                           and self.headers.get("Content-Type") == "application/json")
                if step == "captcha":
                    body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                    data = json.loads(body)
                    meta = data.pop("meta", {})
                    correct = (correct and method == "POST" and not query
                               and self.headers.get("Accept") == "application/json;charset=UTF-8"
                               and self.headers.get("X-Client-Version") == "1.10.0.2633"
                               and data == {"client_id": client_id, "device_id": device_id,
                                            "action": "get:/drive/v1/share", "captcha_token": "",
                                            "redirect_uri": "xlaccsdk01://xunlei.com/callback?state=harbor"}
                               and meta.get("timestamp", "").isdigit()
                               and meta.get("captcha_sign", "").startswith("1.")
                               and len(meta["captcha_sign"]) == 34
                               and meta.get("client_version") == "1.10.0.2633"
                               and meta.get("package_name") == "com.xunlei.browser")
                else:
                    pass_code = case.get("pass_code", "")
                    if label == "Rust":
                        pass_code = case.get("rust_pass_code", pass_code)
                    correct = (correct and method == "GET"
                               and query == {"share_id": [name], "pass_code": [pass_code], "limit": ["100"],
                                             "pass_code_token": [""], "page_token": [""],
                                             "thumbnail_size": ["SIZE_SMALL"]}
                               and self.headers.get("Origin") == "https://pan.xunlei.com"
                               and self.headers.get("Referer") == "https://pan.xunlei.com/"
                               and self.headers.get("X-Captcha-Token") == case.get("captcha_token"))
            else:
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                try:
                    data = mobile_request(body)
                except (ValueError, subprocess.CalledProcessError):
                    self.reject("invalid mobile request body")
                    return
                name = individual_case["name"]
                expected_password = individual_case["password"]
                link_id = individual_case.get("go_link_id", name) if label == "Go" else name
                correct = (method == "POST" and not query
                           and self.headers.get("Accept") == accept
                           and self.headers.get("Content-Type") == "application/json"
                           and self.headers.get("Hcy-Cool-Flag") == "1"
                           and self.headers.get("X-Deviceinfo", "").startswith("||3|12.27.0|chrome|")
                           and data == {"getOutLinkInfoReq": {"account": "", "linkID": link_id,
                                                               "passwd": expected_password, "caSrt": 1, "coSrt": 1,
                                                               "srtDr": 0, "bNum": 1, "pCaID": "root", "eNum": 200},
                                        "commonAccountInfo": {"account": "", "accountType": 1}})
            case = fixtures.get(name)
            if not correct or case is None or case["disk"] != disk:
                self.reject("request did not match fixture")
                return
            with lock:
                observed = requests.setdefault(name, [])
                observed.append(step)
                steps = case.get("steps", {"share": case})
                in_order = observed == list(steps)[:len(observed)]
            if not in_order:
                self.reject("unexpected step order")
                return
            reply = steps[step]
            data = reply["body"].encode()
            self.send_response(reply["status"])
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_args):
            pass

    with tempfile.TemporaryDirectory() as directory:
        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=directory, check=True, capture_output=True)

        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-subj", "/CN=PanSou contract CA", "-addext", "basicConstraints=critical,CA:TRUE",
                "-keyout", "ca.key", "-out", "ca.pem")
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=cloud.189.cn",
                "-keyout", "fixture.key", "-out", "fixture.csr")
        ext = Path(directory) / "extensions.cnf"
        ext.write_text("subjectAltName=" + ",".join(f"DNS:{host}" for host in hosts)
                       + "\nextendedKeyUsage=serverAuth\n")
        openssl("x509", "-req", "-days", "1", "-in", "fixture.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-extfile", ext.name, "-out", "fixture.pem")
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(Path(directory) / "fixture.pem", Path(directory) / "fixture.key")
        lock = threading.Lock()
        with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
            worker = threading.Thread(target=proxy.serve_forever)
            worker.start()
            try:
                def replay(port, batch):
                    items = [{"disk_type": case["disk"], "url": share_url(case),
                              "password": case.get("password", password if "steps" in case else legacy_password)}
                             for case in batch]
                    payload = json.dumps({"items": items})
                    code, _, result = request(port, "POST", "/api/check/links", payload,
                                              {"Content-Type": "application/json"})
                    compare(f"{label} HTTPS fixture status", code, 200)
                    return result["results"]

                batch = [case for case in cases if case["disk"] not in ("xunlei", "mobile")]
                individual = [case for case in cases if case["disk"] in ("xunlei", "mobile")]
                for label, executable in (("Go", go), ("Rust", rust)):
                    requests = {}
                    rejected = []
                    individual_case = None
                    env = {"SSL_CERT_FILE": str(Path(directory) / "ca.pem"),
                           "PROXY": f"http://127.0.0.1:{proxy.server_port}"}
                    with server(executable, env) as port:
                        rows = replay(port, batch)
                        for individual_case in individual:
                            rows.extend(replay(port, [individual_case]))
                    compare(f"{label} HTTPS rejected requests", rejected, [])
                    for row, case in zip(rows, batch + individual, strict=True):
                        steps = case.get("go_steps", list(case.get("steps", ["share"])))
                        if label == "Rust":
                            steps = case.get("rust_steps", list(case.get("steps", ["share"])))
                        compare(f"{label} {case['name']} upstream steps", requests.get(case["name"], []), steps)
                        expected = case.get("rust", case) if label == "Rust" else case
                        compare(f"{label} {case['disk']} {case['name']}",
                                (row["url"], row["normalized_url"], row["state"], row.get("summary", ""), row["cache_hit"]),
                                (expected.get("result_url", share_url(case)), expected_url(case, label),
                                 expected["state"], expected["summary"], expected.get("cache_hit", False)))
            finally:
                proxy.shutdown()
                worker.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("go", type=lambda value: str(Path(value).resolve()))
    parser.add_argument("rust", type=lambda value: str(Path(value).resolve()))
    parser.add_argument("--https-fixtures", action="store_true", help="run TLS fixtures on Linux")
    args = parser.parse_args()
    health_cases(args.go, args.rust)
    api_cases(args.go, args.rust)
    search_result_cases(args.go, args.rust)
    search_concurrency_cases(args.go, args.rust)
    inbound_cases(args.go, args.rust)
    compression_cases(args.go, args.rust)
    auth_cases(args.go, args.rust)
    woniu_cases(args.go, args.rust)
    woniu_session_cases(args.rust)
    check_cases(args.go, args.rust)
    check_proxy_cases(args.go, args.rust)
    if args.https_fixtures:
        check_https_cases(args.go, args.rust)
