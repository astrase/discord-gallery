import asyncio
import http.server
import json
import pathlib
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from datetime import datetime, timezone
from types import SimpleNamespace

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))
import export_gallery as g  # noqa: E402


# テストでは check=None で公開アドレス検査を外し、ローカルのHTTPサーバーに接続する


class _Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        p = self.path
        if p == "/ok":
            body = b"PNGDATA"
            self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers()
            self.wfile.write(body)
        elif p == "/trunc":  # Content-Length より短く切れる
            self.send_response(200); self.send_header("Content-Length", "100000"); self.end_headers()
            self.wfile.write(b"x" * 1000); self.wfile.flush(); self.connection.close()
        elif p == "/big":
            self.send_response(200); self.send_header("Content-Length", "100000"); self.end_headers()
            self.wfile.write(b"x" * 100000)
        elif p == "/stream-big":  # Content-Length なしで上限を超えて流す
            self.send_response(200); self.send_header("Transfer-Encoding", "chunked"); self.end_headers()
            for _ in range(10):
                self.wfile.write(b"100\r\n" + b"y" * 256 + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
        elif p == "/404":
            self.send_response(404); self.end_headers()
        elif p == "/503":
            self.send_response(503); self.end_headers()
        elif p == "/redir":
            self.send_response(302); self.send_header("Location", "/ok"); self.end_headers()
        elif p == "/html":  # 拡張子は画像でも中身がHTML
            body = b"<html><script>alert(1)</script></html>"
            self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers()
            self.wfile.write(body)
        elif p == "/png":
            body = b"\x89PNG\r\n\x1a\n" + b"DATA"
            self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers()
            self.wfile.write(body)
        elif p == "/drip":  # 少しずつ流し続ける
            import time
            self.send_response(200); self.send_header("Content-Length", "100"); self.end_headers()
            self.wfile.write(b"x"); self.wfile.flush()
            time.sleep(0.4)
            try:
                self.wfile.write(b"y" * 99)
            except OSError:
                pass
        else:
            self.send_response(500); self.end_headers()


class ServerCase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        threading.Thread(target=cls.srv.serve_forever, daemon=True).start()
        cls.base = f"http://127.0.0.1:{cls.srv.server_port}"

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()


class UrlGuardTests(unittest.TestCase):
    def test_non_public_destinations_are_blocked(self):
        for url in [
            "http://localhost/a.png", "http://127.0.0.1/a.png", "http://127.1/a.png",
            "http://2130706433/a.png", "http://0x7f000001/a.png", "http://[::1]/a.png",
            "http://10.0.0.5/a.png", "http://192.168.1.1/a.png", "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/a.png",
        ]:
            with self.subTest(url=url):
                # 名前解決できない環境では OSError になる場合もある。どちらでも「取得しない」
                with self.assertRaises((g.PermanentDownloadError, OSError)):
                    g._check_url(url)

    def test_non_http_schemes_are_blocked(self):
        for url in ["file:///etc/passwd", "ftp://example.com/a.png", "javascript:alert(1)"]:
            with self.subTest(url=url), self.assertRaises(g.PermanentDownloadError):
                g._check_url(url)

    def test_public_ip_literal_is_allowed(self):
        g._check_url("https://93.184.216.34/a.png")
        g._check_url("https://93.184.216.34:443/a.png")   # 標準ポートの明示はよい
        g._check_url("http://[64:ff9b::5db8:d822]/a.png")  # NAT64で公開IPv4を指すもの

    def test_embedded_and_special_addresses_are_blocked(self):
        for url in [
            "http://[64:ff9b::7f00:1]/a.png",      # NAT64 -> 127.0.0.1
            "http://[64:ff9b:1::a00:1]/a.png",     # ローカルNAT64 -> 10.0.0.1
            "http://[2001:0:7f00:1::1]/a.png",     # Teredo
            "http://[fec0::1]/a.png",              # サイトローカル
            "http://[ff02::1]/a.png",              # マルチキャスト
            "http://[3fff::1]/a.png", "http://[5f00::1]/a.png",
            "http://192.88.99.1/a.png",
        ]:
            with self.subTest(url=url), self.assertRaises(g.PermanentDownloadError):
                g._check_url(url)

    def test_nonstandard_port_and_credentials_are_blocked(self):
        for url in [
            "http://93.184.216.34:2375/a.png", "https://93.184.216.34:8443/a.png",
            "http://user:pass@93.184.216.34/a.png", "https://93.184.216.34:99999/a.png",
        ]:
            with self.subTest(url=url), self.assertRaises(g.PermanentDownloadError):
                g._check_url(url)

    def test_api_url_allowlist(self):
        import socket as _socket
        from unittest import mock
        public = [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", ("93.184.216.34", 443))]
        with mock.patch.object(g.socket, "getaddrinfo", return_value=public):
            g._check_api_url("https://danbooru.donmai.us/posts/1.json")
            g._check_api_url("https://misskey.io/api/notes/show")
        for url in ["https://evil.example/api", "http://danbooru.donmai.us/posts/1.json",
                    "https://danbooru.donmai.us.evil.example/posts/1.json"]:
            with self.subTest(url=url), self.assertRaises(g.PermanentDownloadError):
                g._check_api_url(url)

    def test_opener_has_no_proxy_or_file_handlers(self):
        # 環境変数のプロキシ経由で公開アドレス検査を素通りできないこと
        types = [type(h).__name__ for h in g._build_opener(g._check_url).handlers]
        self.assertNotIn("ProxyHandler", types)
        self.assertNotIn("FileHandler", types)
        self.assertNotIn("FTPHandler", types)
        self.assertIn("_PinnedHTTPSHandler", types)

    def test_connect_pinned_validates_the_resolution_it_uses(self):
        # 検査と接続で名前解決が分かれていない（DNSリバインディング対策）ことの確認:
        # 解決結果が内部アドレスなら接続前に弾き、公開ならその sockaddr に接続する
        import socket as _socket
        from unittest import mock
        private = [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", ("127.0.0.1", 80))]
        with mock.patch.object(g.socket, "getaddrinfo", return_value=private):
            with self.assertRaises(g.PermanentDownloadError):
                g._connect_pinned("evil.example", 80, 5)
        srv = _socket.socket()
        srv.bind(("127.0.0.1", 0)); srv.listen(1)
        port = srv.getsockname()[1]
        # 公開判定だけ差し替えて、解決された sockaddr へ直接つなぐことを見る
        local = [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", ("127.0.0.1", port))]
        try:
            with mock.patch.object(g.socket, "getaddrinfo", return_value=local), \
                 mock.patch.object(g, "_is_public_ip", return_value=True):
                sock = g._connect_pinned("example.com", port, 5)
                sock.close()
        finally:
            srv.close()

    def test_redirect_to_private_address_is_rechecked(self):
        handler = g._GuardedRedirect(g._check_url)
        req = urllib.request.Request("https://93.184.216.34/start")
        with self.assertRaises((g.PermanentDownloadError, OSError)):
            handler.redirect_request(req, None, 302, "Found", {}, "http://127.1/secret.png")

    def test_connect_pinned_accepts_default_timeout_sentinel(self):
        # http.client の既定 timeout（数値でない目印）を渡しても例外にならないこと
        import socket as _socket
        from unittest import mock
        srv = _socket.socket()
        srv.bind(("127.0.0.1", 0)); srv.listen(1)
        port = srv.getsockname()[1]
        local = [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", ("127.0.0.1", port))]
        try:
            with mock.patch.object(g.socket, "getaddrinfo", return_value=local), \
                 mock.patch.object(g, "_is_public_ip", return_value=True):
                sock = g._connect_pinned("example.com", port, _socket._GLOBAL_DEFAULT_TIMEOUT)
                self.assertEqual(sock.getsockopt(_socket.IPPROTO_TCP, _socket.TCP_NODELAY), 1)
                sock.close()
        finally:
            srv.close()

    def test_pinned_https_verifies_hostname_against_certificate(self):
        # 接続先IPを固定しつつ、SNI・証明書検証は元のホスト名で行う結合テスト
        import shutil, socket as _socket, ssl, subprocess
        from unittest import mock
        if not shutil.which("openssl"):
            self.skipTest("openssl がない")
        with tempfile.TemporaryDirectory() as d:
            cert, key = f"{d}/cert.pem", f"{d}/key.pem"
            r = subprocess.run(
                ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-keyout", key, "-out", cert,
                 "-days", "1", "-nodes", "-subj", "/CN=example.com",
                 "-addext", "subjectAltName=DNS:example.com"],
                capture_output=True)
            if r.returncode != 0:
                self.skipTest("証明書を生成できない")
            srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.load_cert_chain(cert, key)
            srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            port = srv.server_port
            local = [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", ("127.0.0.1", port))]
            client_ctx = ssl.create_default_context(cafile=cert)
            try:
                with mock.patch.object(g.socket, "getaddrinfo", return_value=local), \
                     mock.patch.object(g, "_is_public_ip", return_value=True):
                    conn = g._PinnedHTTPSConnection("example.com", port, context=client_ctx, timeout=5)
                    conn.request("GET", "/ok")
                    resp = conn.getresponse()
                    self.assertEqual(resp.read(), b"PNGDATA")
                    conn.close()
                    # 証明書とホスト名が合わなければ検証で落ちる
                    bad = g._PinnedHTTPSConnection("other.example", port, context=client_ctx, timeout=5)
                    with self.assertRaises(ssl.SSLError):
                        bad.request("GET", "/ok")
                    bad.close()
            finally:
                srv.shutdown()

    def test_download_refuses_localhost_before_connecting(self):
        with tempfile.TemporaryDirectory() as d, self.assertRaises(g.PermanentDownloadError):
            g.download("http://127.0.0.1:9/a.png", pathlib.Path(d) / "a.png")


class DownloadTests(ServerCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.dir = pathlib.Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def _dl(self, path, name="f.bin", **kw):
        dest = self.dir / name
        g.download(self.base + path, dest, check=None, **kw)
        return dest

    def test_success_replaces_part_file(self):
        dest = self._dl("/ok")
        self.assertEqual(dest.read_bytes(), b"PNGDATA")
        self.assertFalse((self.dir / "f.bin.part").exists())

    def test_truncated_download_fails_and_leaves_nothing(self):
        with self.assertRaises(OSError):
            self._dl("/trunc")
        self.assertEqual(list(self.dir.iterdir()), [])

    def test_content_length_over_limit_is_permanent(self):
        with self.assertRaises(g.PermanentDownloadError):
            self._dl("/big", max_bytes=1000)
        self.assertEqual(list(self.dir.iterdir()), [])

    def test_streaming_over_limit_is_permanent_and_cleans_up(self):
        with self.assertRaises(g.PermanentDownloadError):
            self._dl("/stream-big", max_bytes=1000)
        self.assertEqual(list(self.dir.iterdir()), [])

    def test_404_is_permanent_503_is_transient(self):
        with self.assertRaises(g.PermanentDownloadError):
            self._dl("/404")
        with self.assertRaises(urllib.error.HTTPError) as cm:
            self._dl("/503")
        self.assertNotIsInstance(cm.exception, g.PermanentDownloadError)

    def test_same_host_redirect_still_works(self):
        self.assertEqual(self._dl("/redir").read_bytes(), b"PNGDATA")

    def test_html_disguised_as_png_is_not_saved(self):
        with self.assertRaises(g.PermanentDownloadError):
            self._dl("/html", name="f.png")
        self.assertEqual(list(self.dir.iterdir()), [])
        dest = self._dl("/png", name="f.png")
        self.assertTrue(dest.read_bytes().startswith(b"\x89PNG"))

    def test_mp4_mov_without_ftyp_head_box_is_saved(self):
        # ftyp で始まらない古い QuickTime 等（wide/moov/mdat/free/skip/pnot 先頭）も保存できる
        for box in (b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot"):
            with self.subTest(box=box):
                self.assertTrue(g._looks_like_media(b"\x00\x00\x00\x18" + box + b"DATA"))
        self.assertFalse(g._looks_like_media(b"<html><script>alert(1)</script>"))

    def test_slow_drip_hits_the_deadline(self):
        with self.assertRaises(TimeoutError):
            self._dl("/drip", deadline=0.1)
        self.assertEqual(list(self.dir.iterdir()), [])


# ---- 走査・再試行 ----------------------------------------------------------

class FakeChannel:
    def __init__(self, cid, name, messages):
        self.id, self.name, self._messages = cid, name, messages

    async def history(self, limit=None, oldest_first=True, after=None):
        for m in self._messages:
            if after is None or m.id > after.id:
                yield m


def fake_msg(mid, filename="a.png", content=""):
    att = SimpleNamespace(filename=filename, url=f"https://cdn.example/{mid}/{filename}")
    return SimpleNamespace(id=mid, content=content, attachments=[att], embeds=[], author="user#0",
                           created_at=datetime(2026, 12, 26, 0, 0, tzinfo=timezone.utc))


def new_stats():
    return {"added": 0, "scanned": 0, "attach_seen": 0, "embed_seen": 0}


class ScanRetryTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self._old_media = g.MEDIA
        g.MEDIA = pathlib.Path(self._tmp.name) / "media"

    def tearDown(self):
        g.MEDIA = self._old_media
        self._tmp.cleanup()

    def run_scan(self, channel, state, items, seen, dl):
        return asyncio.run(g.scan_channel(channel, state, items, seen, new_stats(), dl))

    def test_transient_failure_freezes_state_and_is_retried_without_duplicates(self):
        ch = FakeChannel(7, "general", [fake_msg(1), fake_msg(2), fake_msg(3)])
        items, seen, state = [], set(), {}

        async def flaky(url, dest):
            if "/2/" in url:
                raise TimeoutError("timed out")
            dest.write_bytes(b"ok")

        self.assertTrue(self.run_scan(ch, state, items, seen, flaky))
        self.assertEqual(state["7"], "1")                       # 失敗した2の手前まで
        self.assertEqual(sorted(i["message_id"] for i in items), ["1", "3"])

        async def fine(url, dest):
            dest.write_bytes(b"ok")

        self.assertFalse(self.run_scan(ch, state, items, seen, fine))
        self.assertEqual(state["7"], "3")
        self.assertEqual(sorted(i["message_id"] for i in items), ["1", "2", "3"])  # 3は重複しない

    def test_permanent_failure_does_not_block_progress(self):
        ch = FakeChannel(8, "art", [fake_msg(1), fake_msg(2)])
        items, seen, state = [], set(), {}

        async def gone(url, dest):
            if "/1/" in url:
                raise g.PermanentDownloadError("HTTP 404")
            dest.write_bytes(b"ok")

        self.assertFalse(self.run_scan(ch, state, items, seen, gone))
        self.assertEqual(state["8"], "2")
        self.assertEqual([i["message_id"] for i in items], ["2"])

    def test_dead_link_gives_up_after_max_transient_failures(self):
        # 消えたドメインの直リンクで読み取り位置が永久に止まらないこと
        ch = FakeChannel(11, "general", [fake_msg(1), fake_msg(2), fake_msg(3)])
        items, seen, state = [], set(), {}
        calls = []

        async def dead(url, dest):
            calls.append(url)
            if "/1/" in url:
                raise OSError("Name or service not known")
            dest.write_bytes(b"ok")

        for _ in range(g.MAX_TRANSIENT_FAILURES - 1):
            self.assertTrue(self.run_scan(ch, state, items, seen, dead))
            self.assertNotIn("11", state)  # まだ位置は進まない
        # 上限に達した回で恒久扱いになり、位置が最後まで進む
        self.assertFalse(self.run_scan(ch, state, items, seen, dead))
        self.assertEqual(state["11"], "3")
        self.assertEqual(sorted(i["message_id"] for i in items), ["2", "3"])
        # state を手で戻しても、失敗回数が残っているので再び止まらない（試行もしない）
        before = len(calls)
        rewound = {k: v for k, v in state.items() if k.startswith("__fail__:")}
        self.assertFalse(self.run_scan(ch, rewound, items, seen, dead))
        self.assertEqual(len(calls), before)

    def test_existing_file_is_not_downloaded_again(self):
        ch = FakeChannel(9, "x", [fake_msg(1)])
        calls = []

        async def dl(url, dest):
            calls.append(url)
            dest.write_bytes(b"ok")

        items, seen, state = [], set(), {}
        self.run_scan(ch, state, items, seen, dl)
        items2, seen2 = [], set()
        self.run_scan(ch, {}, items2, seen2, dl)  # state なし・index なしで再構築
        self.assertEqual(len(calls), 1)
        self.assertEqual(len(items2), 1)

    def test_direct_link_and_embed_not_duplicated_on_reread_after_restart(self):
        # seen を index から復元し直して読み直しても（frozen 後の再実行・再起動）、
        # 直リンク・埋め込みの item が重複しないこと
        m = fake_msg(1, filename="note.txt", content="see https://img.example/a.jpg?x=1).")
        m.embeds = [SimpleNamespace(
            image=None, video=None,
            thumbnail=SimpleNamespace(url="https://img.example/t.png"))]
        ch = FakeChannel(12, "general", [m])
        calls = []

        async def dl(url, dest):
            calls.append(url)
            dest.write_bytes(b"ok")

        items, seen, state = [], set(), {}
        self.run_scan(ch, state, items, seen, dl)
        self.assertEqual(len(items), 2)
        # 再起動相当: seen は index から復元、state は frozen で進んでいない想定
        seen2 = g._seen_from_items(items)
        self.run_scan(ch, {}, items, seen2, dl)
        self.assertEqual(len(items), 2)          # 重複しない
        self.assertEqual(len(calls), 2)          # 再取得もしない

    def test_given_up_item_recovers_when_file_exists(self):
        # 諦め済み（失敗上限）でもファイルが存在すれば item を復旧すること
        import hashlib
        ch = FakeChannel(13, "general", [fake_msg(1)])
        name = hashlib.sha1(b"1:a.png").hexdigest()[:12] + ".png"
        dest = g.MEDIA / "general" / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(b"ok")
        calls = []

        async def dl(url, dest_):
            calls.append(url)
            dest_.write_bytes(b"ok")

        items, seen = [], set()
        state = {"__fail__:1:a.png": str(g.MAX_TRANSIENT_FAILURES)}
        self.assertFalse(self.run_scan(ch, state, items, seen, dl))
        self.assertEqual(len(items), 1)
        self.assertEqual(calls, [])              # ダウンロードはしない
        self.assertNotIn("__fail__:1:a.png", state)  # 失敗回数は消える
        self.assertEqual(state["13"], "1")

    def test_full_message_text_is_used_for_source_urls(self):
        long_text = "a" * 500 + " https://x.com/someone/status/1"
        ch = FakeChannel(10, "x", [fake_msg(1, content=long_text)])
        items, seen, state = [], set(), {}

        async def dl(url, dest):
            dest.write_bytes(b"ok")

        self.run_scan(ch, state, items, seen, dl)
        self.assertEqual(items[0]["source_urls"], ["https://x.com/someone/status/1"])


# ---- 小さな関数 -----------------------------------------------------------

class HelperTests(unittest.TestCase):
    def test_proxy_env_detection(self):
        from unittest import mock
        with mock.patch.dict(g.os.environ, {}, clear=True):
            self.assertFalse(g._proxy_env_set())
            self.assertTrue(g._proxy_env_set({"HTTPS_PROXY": "http://proxy:8080"}))
        with mock.patch.dict(g.os.environ, {"all_proxy": "socks5://127.0.0.1:1080"}, clear=True):
            self.assertTrue(g._proxy_env_set())

    def test_safe_name(self):
        self.assertEqual(g._safe_name(".."), "channel")
        self.assertEqual(g._safe_name(" . . "), "channel")
        self.assertEqual(g._safe_name("a/b:c"), "a_b_c")
        self.assertEqual(g._safe_name("CON"), "_CON")
        self.assertEqual(g._safe_name("conin$"), "_conin$")
        self.assertEqual(g._safe_name("a\x00b\nc"), "a_b_c")
        self.assertEqual(g._safe_name("ふつう"), "ふつう")

    def test_safe_name_truncates_long_names_without_colliding(self):
        a = g._safe_name("あ" * 100)
        b = g._safe_name("あ" * 99 + "い")
        self.assertLessEqual(len(a.encode()), 100)
        self.assertNotEqual(a, b)

    def test_migrate_legacy_never_moves_files_from_outside_gallery(self):
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / ".env").write_text("DISCORD_TOKEN=secret", encoding="utf-8")
            out = root / "gallery"
            (out / "media").mkdir(parents=True)
            (out / "media" / "a.png").write_bytes(b"ok")
            old = g.OUT
            g.OUT = out
            try:
                items = [
                    {"file": "../.env", "channel": "c"},          # 外のファイルを中へ移せない
                    {"file": "media/..\\..\\.env", "channel": "c"},
                    {"file": "media/a.png", "channel": "chan"},   # 旧形式は移行する
                ]
                g._migrate_legacy(items)
            finally:
                g.OUT = old
            self.assertTrue((root / ".env").exists())
            self.assertEqual(items[0]["file"], "../.env")
            self.assertEqual(items[2]["file"], "media/chan/a.png")
            self.assertTrue((out / "media" / "chan" / "a.png").exists())

    def test_clean_artist_url(self):
        self.assertEqual(g._clean_artist_url("https://x.com/someone"), "https://x.com/someone")
        for bad in ["javascript:alert(1)", "data:text/html,hi", "https://x.com@evil.example/",
                    "https://x.com\\@evil.example/", "https://x.com/a b", "", None, 42]:
            self.assertIsNone(g._clean_artist_url(bad), bad)

    def test_load_env_handles_bom_quotes_export(self):
        with tempfile.TemporaryDirectory() as d:
            old = g.ROOT
            g.ROOT = pathlib.Path(d)
            try:
                (g.ROOT / ".env").write_bytes(
                    "\ufeffDISCORD_TOKEN=\"abc\"\nexport GUILD_IDS='1,2'\n# c\nCHANNEL_IDS=3\n".encode("utf-8"))
                env = g.load_env()
            finally:
                g.ROOT = old
        self.assertEqual(env, {"DISCORD_TOKEN": "abc", "GUILD_IDS": "1,2", "CHANNEL_IDS": "3"})

    def test_int_list_rejects_garbage(self):
        self.assertEqual(g._int_list("1, 2,", "X"), [1, 2])
        with self.assertRaises(SystemExit):
            g._int_list("1,abc", "X")

    def test_misskey_allowlist_default(self):
        self.assertIn("misskey.io", g.MISSKEY_HOSTS)
        self.assertNotIn("misskey-evil.example", g.MISSKEY_HOSTS)


class HtmlSafetyTests(unittest.TestCase):
    def test_embedded_json_cannot_break_out_of_script(self):
        item = dict(message_id="1", filename="a.png", file="media/c/a.png", channel="c", author="u",
                    created_at="2026-12-26T00:00:00+00:00", artist="", artist_urls=[], tags=[],
                    source_urls=[], content="x </script><script>alert(1)</script>")
        with tempfile.TemporaryDirectory() as d:
            old = g.OUT
            g.OUT = pathlib.Path(d)
            try:
                g.write_html([item])
                page = (g.OUT / "index.html").read_text(encoding="utf-8")
            finally:
                g.OUT = old
        self.assertNotIn("</script><script>alert(1)", page)
        self.assertIn("\\u003c/script\\u003e", page)
        self.assertIn("Content-Security-Policy", page)
        self.assertIn('name="referrer" content="no-referrer"', page)
        self.assertIn('rel="noopener noreferrer"', page)

    def test_date_uses_configured_offset(self):
        item = dict(message_id="1", filename="a.png", file="media/c/a.png", channel="c", author="u",
                    created_at="2026-12-26T20:00:00+00:00", artist="", artist_urls=[], tags=[],
                    source_urls=[], content="x")
        with tempfile.TemporaryDirectory() as d:
            old_out, old_tz = g.OUT, g.TZ_OFFSET_HOURS
            g.OUT = pathlib.Path(d)
            g.TZ_OFFSET_HOURS = 9
            try:
                g.write_html([item])
                page = (g.OUT / "index.html").read_text(encoding="utf-8")
            finally:
                g.OUT, g.TZ_OFFSET_HOURS = old_out, old_tz
        self.assertIn("2026-12-27", page)  # UTC 20:00 は日本時間で翌日


# ---- main() の流れ（Discordは偽物に差し替え）--------------------------------

class FakeClient:
    registry = {}

    def __init__(self, intents=None):
        self._on_ready = None
        self.closed = False

    def event(self, fn):
        self._on_ready = fn
        return fn

    def get_guild(self, gid):
        return self.registry.get(gid)

    def get_channel(self, cid):
        return None

    async def start(self, token):
        await self._on_ready()
        await self._on_ready()  # 再接続で on_ready が2回呼ばれても二重実行しない

    async def close(self):
        self.closed = True


class FakeTextChannel(FakeChannel):
    threads = []

    def permissions_for(self, me):
        return SimpleNamespace(read_message_history=True)

    async def archived_threads(self, limit=None):
        return
        yield  # pragma: no cover


class ForbiddenChannel(FakeTextChannel):
    async def history(self, limit=None, oldest_first=True, after=None):
        raise g.discord.Forbidden(SimpleNamespace(status=403, reason="Forbidden"), "Missing Access")
        yield  # pragma: no cover


class MainFlowTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        root = pathlib.Path(self._tmp.name)
        (root / ".env").write_text("DISCORD_TOKEN=x\nGUILD_IDS=1\n", encoding="utf-8")
        self._saved = (g.ROOT, g.OUT, g.MEDIA, g.download, g.discord.Client)
        g.ROOT, g.OUT, g.MEDIA = root, root / "gallery", root / "gallery" / "media"
        self.calls = []

        def fake_download(url, dest, **kw):
            self.calls.append(url)
            pathlib.Path(dest).write_bytes(b"ok")

        g.download = fake_download
        g.discord.Client = FakeClient

    def tearDown(self):
        g.ROOT, g.OUT, g.MEDIA, g.download, g.discord.Client = self._saved
        self._tmp.cleanup()

    def guild(self, *channels):
        return SimpleNamespace(name="G", me=object(), text_channels=list(channels), forums=[])

    def test_unreadable_channel_is_skipped_but_others_are_saved_and_exit_code_is_1(self):
        good = FakeTextChannel(10, "good", [fake_msg(100), fake_msg(101)])
        FakeClient.registry = {1: self.guild(ForbiddenChannel(11, "secret", []), good)}
        with self.assertRaises(SystemExit) as cm:
            asyncio.run(g.main())
        self.assertEqual(cm.exception.code, 1)
        index = json.loads((g.OUT / "index.json").read_text(encoding="utf-8"))
        self.assertEqual(sorted(i["message_id"] for i in index), ["100", "101"])
        self.assertEqual(json.loads((g.OUT / "state.json").read_text(encoding="utf-8")), {"10": "101"})
        self.assertTrue((g.OUT / "index.html").exists())

    def test_clean_run_returns_normally_and_second_run_is_incremental(self):
        ch = FakeTextChannel(10, "good", [fake_msg(100)])
        FakeClient.registry = {1: self.guild(ch)}
        asyncio.run(g.main())
        self.assertEqual(len(self.calls), 1)
        ch._messages.append(fake_msg(101))
        asyncio.run(g.main())
        self.assertEqual(len(self.calls), 2)  # 100 は再取得しない
        index = json.loads((g.OUT / "index.json").read_text(encoding="utf-8"))
        self.assertEqual(sorted(i["message_id"] for i in index), ["100", "101"])
        self.assertFalse(list(g.OUT.glob("*.tmp")))

    def test_transient_failure_keeps_state_behind_and_next_run_recovers(self):
        ch = FakeTextChannel(10, "good", [fake_msg(100), fake_msg(101)])
        FakeClient.registry = {1: self.guild(ch)}
        real = g.download

        def flaky(url, dest, **kw):
            if "/101/" in url and not getattr(flaky, "healed", False):
                raise TimeoutError("timed out")
            real(url, dest)

        g.download = flaky
        asyncio.run(g.main())  # 一時的な失敗はエラー終了にしない（次回再試行）
        state = json.loads((g.OUT / "state.json").read_text(encoding="utf-8"))
        self.assertEqual(state, {"10": "100", "__fail__:101:a.png": "1"})  # 失敗回数も保存される
        flaky.healed = True
        asyncio.run(g.main())
        index = json.loads((g.OUT / "index.json").read_text(encoding="utf-8"))
        self.assertEqual(sorted(i["message_id"] for i in index), ["100", "101"])
        self.assertEqual(json.loads((g.OUT / "state.json").read_text(encoding="utf-8")), {"10": "101"})


if __name__ == "__main__":
    unittest.main()
