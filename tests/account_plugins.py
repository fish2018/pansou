"""Replay the three account sources through PanSou on port 8888.

Pass a server binary or prefix its path with a container runner and options.
The server process needs access to the fixture CA at the same path.
"""

import argparse
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit

from http_contract import request

QQ = "pd.qq.com"
WEIBO = "weibo.com"
MOBILE = "m.weibo.cn"
GYING = "www.xn--wcv59z.com"
PORT = 8888
PROXY_PORT = 18888


def replay(command):
    seen = Counter()
    errors = []
    cookies = {QQ: "p_skey=test-key", WEIBO: "SUB=desktop", MOBILE: "SUB=mobile", GYING: "sid=gying"}
    resolved = "592843764045681811"
    qq_api = "/qunng/guild/gotrpc/auth/"
    qq_resolve = qq_api + "trpc.group_pro.cmd0x907e.Cmd0x907e/HandleProcess"
    qq_search = qq_api + "trpc.group_pro.in_guild_search_svr.InGuildSearch/NewSearch"
    with tempfile.TemporaryDirectory() as directory:
        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=directory, check=True, capture_output=True)

        ca = Path(directory) / "ca.pem"
        # Both OpenSSL and the LibreSSL shipped with macOS support -config.
        Path(directory, "ca.cnf").write_text(
            "[req]\ndistinguished_name=dn\nx509_extensions=ca\n[dn]\n[ca]\n"
            "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n")
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-subj", "/CN=PanSou account fixture CA", "-config", "ca.cnf",
                "-keyout", "ca.key", "-out", ca.name)
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={QQ}",
                "-keyout", "fixture.key", "-out", "fixture.csr")
        ext = Path(directory) / "extensions.cnf"
        ext.write_text("subjectAltName=" + ",".join(f"DNS:{host}" for host in (*cookies, "t.me"))
                       + "\nextendedKeyUsage=serverAuth\n")
        openssl("x509", "-req", "-days", "1", "-in", "fixture.csr", "-CA", ca.name, "-CAkey", "ca.key",
                "-CAcreateserial", "-extfile", ext.name, "-out", "fixture.pem")
        Path(directory).chmod(0o755)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(Path(directory) / "fixture.pem", Path(directory) / "fixture.key")

        class Proxy(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_CONNECT(self):
                if self.path not in {f"{host}:443" for host in (*cookies, "t.me")}:
                    errors.append(f"unexpected tunnel {self.path}")
                    self.send_error(400)
                    return
                self.send_response(200)
                self.end_headers()
                with tls.wrap_socket(self.connection, server_side=True) as conn:
                    Proxy(conn, self.client_address, self.server)

            def do_GET(self):
                self.reply()

            def do_POST(self):
                self.reply()

            def do_HEAD(self):
                assert self.headers["Host"] == "t.me" and self.headers.get("Cookie") is None
                self.send_response(200)
                self.end_headers()

            def reply(self):
                try:
                    status, headers, data = self.fixture()
                except (AssertionError, KeyError, ValueError) as error:
                    errors.append(f"{self.command} {self.path}: {error}")
                    self.send_error(400)
                    return
                body = (data if isinstance(data, str) else json.dumps(data)).encode()
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def fixture(self):
                host = self.headers["Host"]
                assert self.headers["Cookie"] == cookies[host], "wrong session scope"
                url = urlsplit(self.path)
                query = parse_qs(url.query)
                seen[host, url.path] += 1
                ok = lambda data: (200, {}, data)
                if host == QQ:
                    assert self.command == "POST"
                    assert self.headers["X-QQ-Client-AppId"] == "537246381"
                    assert self.headers["Origin"] == "https://pd.qq.com"
                    assert query["bkn"] == ["2094044315"]
                    data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    if url.path == qq_resolve:
                        assert data["guild_num"] == "pd97631607"
                        assert query["forGuildId"] == ["1"]
                        assert json.loads(self.headers["x-oidb"])["uint32_service_type"] == 1
                        return ok({"retcode": 0, "data": {"cmd0xf57_rsp": {"rpt_rsp_guild_info_list": [
                            {"uint64_guild_id": resolved, "uint32_result": 0}
                        ]}}})
                    assert url.path == qq_search and data["guild_id"] == resolved and data["query"] == "Demo"
                    assert json.loads(self.headers["x-oidb"])["uint32_command"] == "0x9287"
                    return ok({"retcode": 0, "data": {"union_result": {"guild_feeds": [{
                        "title": "名称：Demo QQ\n第二行", "content": "https://pan.quark.cn/s/qq 提取码：qq12",
                        "create_time": "1760000000", "images": [{"url": "https://example.test/qq.png"}],
                    }]}}})
                assert self.command == "GET"
                if host == WEIBO:
                    assert url.path == "/ajax/profile/searchblog" and query["uid"] == ["123"]
                    assert query["feature"] == ["0"]
                    if query["q"] == ["expired"]:
                        return 401, {}, {}
                    assert query["q"] == ["Demo"]
                    posts = []
                    if query["page"] == ["1"]:
                        posts = [
                            {"id": 9223372036854775809, "text_raw": "Demo 微博 https://t.cn/direct 提取码：wb12",
                             "created_at": "Fri Dec 27 15:04:05 +0800 2024",
                             "url_struct": [{"short_url": "https://t.cn/direct", "long_url": "https://pan.baidu.com/s/weibo"}]},
                            {"idstr": "456", "text": "<p>微博评论</p>",
                             "created_at": "Fri Dec 27 15:04:05 +0800 2024"},
                        ]
                    return ok({"ok": 1, "data": {"list": posts}})
                if host == MOBILE:
                    assert url.path == "/comments/hotflow" and query["id"] == query["mid"] == ["456"]
                    return ok({"ok": True, "data": {"data": [{"text": '<a href="https://weibo.cn/sinaurl?u=https%3A%2F%2Fdrive.uc.cn%2Fs%2Fcomment">网页链接</a> 提取码：uc12'}]}})
                assert host == GYING
                if url.path == "/search":
                    if query["q"] == ["protected"]:
                        return ok("<html><title>浏览器安全验证</title></html>")
                    if query["q"] == ["redirect"]:
                        return 302, {"Location": "https://weibo.com/ajax/profile/searchblog"}, ""
                    assert query == {"q": ["Demo"], "type": ["0"], "mode": ["2"]}
                    return ok('<script>_obj.search = {"l":{"title":["Demo 教父","Demo 缺项"],"d":["mv"],"i":["A123","A124"],"year":[2025]}};</script>')
                assert url.path == "/res/downurl/mv/A123"
                if query == {"tab": ["pan"]}:
                    return ok({"code": 0, "panlist": {"url": ["https://pan.quark.cn/s/gying"], "p": ["gy12"]}})
                assert query == {"tab": ["bt"]}
                return ok({"code": 200, "downlist": {"list": {"m": ["a" * 40], "t": ["Demo HD"]}}})

        proxy = ThreadingHTTPServer(("127.0.0.1", PROXY_PORT), Proxy)
        worker = threading.Thread(target=proxy.serve_forever, daemon=True)
        worker.start()
        settings = {
            "SSL_CERT_FILE": str(ca), "PROXY": f"http://127.0.0.1:{PROXY_PORT}", "NO_PROXY": "",
            "PORT": str(PORT), "CACHE_PATH": str(Path(directory) / "cache"), "PANSOU_MEMORY_MIB": "256",
            "TOKIO_WORKER_THREADS": "2", "ENABLED_PLUGINS": "qqpd,weibo,gying", "CHANNELS": "",
            "AUTH_ENABLED": "1", "AUTH_USERS": "reader:fixture",
        }
        accounts = {
            "qqpd": {"cookie": cookies[QQ], "targets": "pd97631607"},
            "weibo": {"cookie": cookies[WEIBO], "mobile_cookie": cookies[MOBILE], "targets": "123"},
            "gying": {"cookie": cookies[GYING]},
        }
        try:
            command = [part.replace("{fixture_dir}", directory) for part in command]
            run_server(command, settings, accounts, seen, errors)
        finally:
            proxy.shutdown()
            proxy.server_close()
            worker.join()


def run_server(command, settings, accounts, seen, errors):
    import os
    import time

    def call(method, path, body=None, token=None):
        headers = {"Content-Type": "application/json"} if body is not None else {}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        return request(PORT, method, path, None if body is None else json.dumps(body), headers)

    with tempfile.TemporaryFile() as log:
        server = subprocess.Popen(command, env={**os.environ, **settings}, stdout=log, stderr=log)
        try:
            for _ in range(150):
                if server.poll() is not None:
                    break
                try:
                    code, _, health = call("GET", "/api/health")
                    if code == 200 and set(health.get("plugins", [])) == {"qqpd", "weibo", "gying"}:
                        break
                except OSError:
                    pass
                time.sleep(0.05)
            else:
                raise RuntimeError("account plugins did not start on port 8888")
            assert server.poll() is None
            code, _, body = call("POST", "/api/auth/login", {"username": "reader", "password": "fixture"})
            assert code == 200
            token = body["token"]
            query = {"src": "plugin", "kw": "Demo", "res": "all"}
            assert call("GET", "/api/accounts")[0] == 401
            code, _, states = call("GET", "/api/accounts", token=token)
            assert code == 200 and {s["plugin"]: s["state"] for s in states} == dict.fromkeys(accounts, "unconfigured")
            for plugin, credentials in accounts.items():
                code, _, state = call("POST", f"/api/accounts/{plugin}", {"action": "save", **credentials}, token)
                assert code == 200 and state == {"plugin": plugin, "state": "configured"}
            assert call("POST", "/api/search", query)[0] == 401 and not seen
            code, headers, body = call("POST", "/api/search", query, token)
            assert code == 200 and headers.get("cache-control") == "private, no-store"
            rows = {row["unique_id"]: row for row in body["data"]["results"]}
            assert {id: {link["password"] for link in row["links"]} for id, row in rows.items()} == {
                "qqpd-pd97631607-0": {"qq12"}, "weibo-123-9223372036854775809": {"wb12"},
                "weibo-123-456": {"uc12"}, "gying-mv-A123": {"gy12", ""},
            }, (rows, body["data"]["sources"], seen, errors)
            assert rows["weibo-123-9223372036854775809"]["datetime"] == "2024-12-27T07:04:05Z"
            assert rows["gying-mv-A123"]["title"] == "Demo 教父（2025）"
            assert body["data"]["merged_by_type"]["uc"][0]["password"] == "uc12"
            for word in ("protected", "redirect"):
                code, _, body = call("POST", "/api/search", {**query, "kw": word, "plugins": ["gying"]}, token)
                assert code == 200 and body["data"]["sources"]["plugin"]["state"] == "failed"
            before = seen.copy()
            code, _, body = call("POST", "/api/search", query, token)
            assert code == 200 and body["data"]["sources"]["plugin"]["state"] == "cached" and seen == before
            code, _, health = call("GET", "/api/health")
            assert code == 200 and health["resources"]["cache"]["redb_logical_bytes"] == 0
            code, headers, _ = call("POST", "/api/search", {**query, "kw": "expired", "plugins": ["weibo"]}, token)
            assert code == 503 and headers.get("cache-control") == "private, no-store"
            assert not errors, errors
        except BaseException:
            log.seek(0)
            print(log.read().decode(errors="replace"))
            raise
        finally:
            if server.poll() is None:
                server.terminate()
            server.wait(timeout=10)
        assert server.returncode == 0, server.returncode
    print(f"{PORT} replay passed: {sum(seen.values())} fixture requests, access, cache, expiry and shutdown verified")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    replay(args.command)
