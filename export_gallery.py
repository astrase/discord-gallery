"""Discordサーバーの保存メディアをローカルギャラリー化する。
使い方:
  1. .env に DISCORD_TOKEN=... と CHANNEL_IDS=123,456 を書く
  2. python export_gallery.py
  3. gallery/index.html を開く（または python -m http.server で配信）
"""
import asyncio, hashlib, html, http.client, ipaddress, json, logging, os, pathlib, re, socket, time
import urllib.error, urllib.parse, urllib.request
from datetime import datetime, timedelta
import discord

logging.basicConfig(level=logging.WARNING)

ROOT = pathlib.Path(__file__).parent
OUT = ROOT / "gallery"
MEDIA = OUT / "media"
MEDIA_EXTS = {".png", ".jpg", ".jpeg", ".gif", ".webp", ".mp4", ".webm", ".mov"}

MAX_BYTES = 200 * 1024 * 1024      # 1ファイルの上限
MAX_JSON_BYTES = 5 * 1024 * 1024   # 外部APIのJSON応答の上限
DOWNLOAD_DEADLINE = 600            # 1ファイルのダウンロード全体の上限（秒）。少しずつ流す相手で止まらないように
MAX_TRANSIENT_FAILURES = 5         # 一時的な失敗がこの回数に達したら恒久扱い（消えたドメインで読み取り位置が永久に止まらないように）
JSON_DEADLINE = 60                 # 外部APIのJSON取得全体の上限（秒）
MISSKEY_HOSTS = {"misskey.io"}     # enrich で問い合わせてよい Misskey インスタンス（.env の MISSKEY_HOSTS で追加）
TZ_OFFSET_HOURS = 9                # 日付表示のUTCからのずれ（.env の TZ_OFFSET_HOURS で変更）
URL_RE = re.compile(r"https?://[^\s<>]+")
_RESERVED_NAMES = {"con", "prn", "aux", "nul", "conin$", "conout$",
                   *(f"com{n}" for n in range(0, 10)), *(f"lpt{n}" for n in range(0, 10))}


def _safe_name(name):
    """チャンネル名・スレッド名をフォルダ名に使える形にする。

    Windows予約名・制御文字・末尾のドット/空白を処理し、長すぎる名前（日本語100文字の
    スレッド名はUTF-8で300バイトになりフォルダを作れない）は、衝突しないよう
    元の名前のハッシュを付けて100バイト以内に切り詰める。
    """
    safe = re.sub(r'[\\/:*?"<>|\x00-\x1f\x7f]', "_", name or "").strip(". ") or "channel"
    if safe.split(".")[0].lower() in _RESERVED_NAMES:
        safe = "_" + safe
    if len(safe.encode()) > 100:
        digest = hashlib.sha1((name or "").encode()).hexdigest()[:8]
        cut = safe.encode()[:91].decode("utf-8", "ignore").strip(". ") or "channel"
        safe = f"{cut}-{digest}"
    return safe


def channel_dir(channel):
    """チャンネル名をフォルダ名に使える形にする"""
    return _safe_name(channel.name)


class PermanentDownloadError(Exception):
    """やり直しても成功しない失敗（404・拒否・サイズ超過・内部アドレス宛など）"""


# ipaddress の is_global が True になる特殊レンジ（NAT64・サイトローカル・マルチキャスト等）も明示的に弾く
_NON_PUBLIC_NETS = [ipaddress.ip_network(n) for n in (
    "0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16",
    "172.16.0.0/12", "192.0.0.0/24", "192.0.2.0/24", "192.88.99.0/24", "192.168.0.0/16",
    "198.18.0.0/15", "198.51.100.0/24", "203.0.113.0/24", "224.0.0.0/4", "240.0.0.0/4",
    "::/128", "::1/128", "64:ff9b:1::/48", "100::/64", "2001::/32", "2001:2::/48", "2001:db8::/32",
    "2001:20::/28", "3fff::/20", "5f00::/16", "fc00::/7", "fe80::/10", "fec0::/10", "ff00::/8",
)]


def _is_public_ip(ip):
    """公開アドレスか。IPv4を埋め込む形式（射影・NAT64・6to4）は埋め込み先で判定する。"""
    if isinstance(ip, ipaddress.IPv6Address):
        embedded = ip.ipv4_mapped or ip.sixtofour
        if embedded is None and ip in ipaddress.ip_network("64:ff9b::/96"):
            embedded = ipaddress.IPv4Address(int(ip) & 0xFFFFFFFF)
        if embedded is not None:
            return _is_public_ip(embedded)
    return ip.is_global and not any(ip in net for net in _NON_PUBLIC_NETS
                                    if net.version == ip.version)


def _resolve_public(host, port):
    """名前解決し、全アドレスが公開アドレスのときだけ接続先リストを返す。

    127.1 や 10進/16進表記、内部アドレスに解決されるDNS名も、実際に名前解決した結果で弾く。
    （名前解決の失敗は OSError のまま通すので、一時的な失敗として再試行される）
    """
    if not host:
        raise PermanentDownloadError("empty host")
    addrs = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    for *_, sockaddr in addrs:
        ip = ipaddress.ip_address(sockaddr[0].split("%")[0])
        if not _is_public_ip(ip):
            raise PermanentDownloadError(f"non-public address blocked: {host} -> {ip}")
    return addrs


def _check_public_host(host):
    _resolve_public(host, None)


def _check_url(url):
    parts = urllib.parse.urlparse(url)
    if parts.scheme not in ("http", "https"):
        raise PermanentDownloadError(f"scheme blocked: {parts.scheme or '(none)'}")
    if parts.username or parts.password:
        raise PermanentDownloadError("url credentials blocked")
    try:
        port = parts.port
    except ValueError:
        raise PermanentDownloadError("invalid port")
    # 標準ポート以外は、公開IPの裏にある別サービスへの盲目的なGET（SSRF）になりうるので弾く
    if port is not None and port != (443 if parts.scheme == "https" else 80):
        raise PermanentDownloadError(f"non-standard port blocked: {port}")
    _check_public_host(parts.hostname)


def _connect_pinned(host, port, timeout, source_address=None):
    """検査した名前解決の結果そのものに接続する。

    「検査してから urllib に再度名前解決させる」と、その間にDNSの答えを
    内部アドレスへ差し替える攻撃（DNSリバインディング）が通ってしまうため、
    接続直前に解決・検査し、その sockaddr へ直接つなぐ。
    """
    # http.client の既定 timeout は socket._GLOBAL_DEFAULT_TIMEOUT（数値でない目印）なので、
    # そのまま settimeout に渡すと例外になる。数値/None 以外は既定（ブロッキング）として扱う
    if timeout is not None and not isinstance(timeout, (int, float)):
        timeout = None
    last_err = None
    for family, socktype, proto, _, sockaddr in _resolve_public(host, port):
        sock = socket.socket(family, socktype, proto)
        try:
            sock.settimeout(timeout)
            if source_address:
                sock.bind(source_address)
            sock.connect(sockaddr)
            try:
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            return sock
        except OSError as e:
            last_err = e
            sock.close()
    raise last_err if last_err else OSError(f"no address for {host}")


class _PinnedHTTPConnection(http.client.HTTPConnection):
    def connect(self):
        self.sock = _connect_pinned(self.host, self.port, self.timeout, self.source_address)


class _PinnedHTTPSConnection(http.client.HTTPSConnection):
    def connect(self):
        # 接続先IPは検査済みのものに固定し、TLSのSNI・証明書検証は元のホスト名で行う
        raw = _connect_pinned(self.host, self.port, self.timeout, self.source_address)
        self.sock = self._context.wrap_socket(raw, server_hostname=self.host)


class _PinnedHTTPHandler(urllib.request.HTTPHandler):
    def http_open(self, req):
        return self.do_open(_PinnedHTTPConnection, req)


class _PinnedHTTPSHandler(urllib.request.HTTPSHandler):
    def https_open(self, req):
        return self.do_open(_PinnedHTTPSConnection, req, context=self._context)


class _GuardedRedirect(urllib.request.HTTPRedirectHandler):
    """リダイレクト先も毎回検査する（check が None のときは検査しない。テスト用）"""
    def __init__(self, check):
        self._check = check

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if self._check is not None:
            self._check(newurl)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _build_opener(check):
    """プロキシ・file・ftp 等のハンドラを持たない opener を作る。

    build_opener の既定では環境変数のプロキシが使われ、プロキシ側で名前解決されるため
    公開アドレス検査を素通りできてしまう。check があるときは接続先IPも固定する。
    """
    opener = urllib.request.OpenerDirector()
    if check is None:
        opener.add_handler(urllib.request.HTTPHandler())
        opener.add_handler(urllib.request.HTTPSHandler())
    else:
        opener.add_handler(_PinnedHTTPHandler())
        opener.add_handler(_PinnedHTTPSHandler())
    opener.add_handler(urllib.request.UnknownHandler())
    opener.add_handler(urllib.request.HTTPDefaultErrorHandler())
    opener.add_handler(urllib.request.HTTPErrorProcessor())
    opener.add_handler(_GuardedRedirect(check))
    return opener


def _looks_like_media(head):
    """先頭バイトが既知の画像/動画形式か。

    拡張子だけ .png で中身がHTMLのファイルを保存すると、ギャラリーをHTTP配信したときに
    ブラウザのコンテンツスニッフィングでHTMLとして実行される恐れがあるため、
    実体がメディアでないものは保存しない（拡張子と形式の不一致は許す）。
    """
    return (head.startswith(b"\x89PNG\r\n\x1a\n") or head.startswith(b"\xff\xd8\xff")
            or head.startswith((b"GIF87a", b"GIF89a"))
            or (head[:4] == b"RIFF" and head[8:12] == b"WEBP")
            # mp4 / mov（ftyp で始まらない古い QuickTime 等も、先頭ボックスの種類で許す）
            or head[4:8] in (b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot")
            or head.startswith(b"\x1a\x45\xdf\xa3"))      # webm (EBML)


def download(url, dest, *, check=_check_url, max_bytes=MAX_BYTES, deadline=DOWNLOAD_DEADLINE):
    """サイズ上限付きの安全なダウンロード。

    - 接続前とリダイレクトのたびに、宛先が公開アドレスか検査し、接続先IPを固定する
    - 一時ファイル(.part)に書いて、完了してから dest に置き換える（途中で切れたファイルを残さない）
    - Content-Length より短く切れた場合は失敗として扱う
    - 全体の期限（deadline秒）を超えたら打ち切る（少しずつ流し続ける相手で止まらない）
    - dest がメディア拡張子なら、中身が画像/動画でないものは保存しない
    - 4xx（408/429を除く）・サイズ超過・内部アドレス宛は PermanentDownloadError、
      それ以外（タイムアウト・5xx・切断）は一時的な失敗として元の例外を投げる
    """
    dest = pathlib.Path(dest)
    if check is not None:
        check(url)
    part = dest.with_name(dest.name + ".part")
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    started = time.monotonic()
    try:
        with _build_opener(check).open(req, timeout=60) as r:
            length = r.headers.get("Content-Length")
            expected = int(length) if length and length.isdigit() else None
            if expected is not None and expected > max_bytes:
                raise PermanentDownloadError("file too large")
            total = 0
            with open(part, "wb") as f:
                while True:
                    chunk = r.read(1024 * 256)
                    if not chunk:
                        break
                    if time.monotonic() - started > deadline:
                        raise TimeoutError("download deadline exceeded")
                    total += len(chunk)
                    if total > max_bytes:
                        raise PermanentDownloadError("file too large")
                    f.write(chunk)
            if expected is not None and total != expected:
                raise OSError(f"incomplete download ({total}/{expected} bytes)")
        if dest.suffix.lower() in MEDIA_EXTS:
            with open(part, "rb") as f:
                if not _looks_like_media(f.read(16)):
                    raise PermanentDownloadError("not a media file")
        part.replace(dest)
    except urllib.error.HTTPError as e:
        part.unlink(missing_ok=True)
        if 400 <= e.code < 500 and e.code not in (408, 429):
            raise PermanentDownloadError(f"HTTP {e.code}") from e
        raise
    except BaseException:
        part.unlink(missing_ok=True)
        raise


async def _download_async(url, dest):
    # 同期の urllib をイベントループから切り離す（Discordのheartbeatを止めない）
    await asyncio.to_thread(download, url, dest)


def load_env():
    env = {}
    p = ROOT / ".env"
    if p.exists():
        # utf-8-sig: Windowsのメモ帳で保存したBOM付きでも先頭キーが壊れない
        for line in p.read_text(encoding="utf-8-sig").splitlines():
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            if line.startswith("export "):
                line = line[7:].lstrip()
            k, v = line.split("=", 1)
            v = v.strip()
            if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
                v = v[1:-1]
            env[k.strip()] = v
    return env


def _int_list(text, label):
    out = []
    for x in (text or "").split(","):
        if x.strip():
            try:
                out.append(int(x))
            except ValueError:
                raise SystemExit(f".env の {label} は数字のIDをカンマ区切りで書いてください: {x.strip()!r}")
    return out


def _load_json(path, default):
    if not path.exists():
        return default
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError:
        raise SystemExit(f"{path} が壊れています。退避または削除してから再実行してください")


def _write_json_atomic(path, data, **kw):
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, **kw), encoding="utf-8")
    tmp.replace(path)


def _failure_count(state, key):
    try:
        return int(state.get("__fail__:" + key, 0))
    except (TypeError, ValueError):
        return 0


def _clean_url(url):
    """直リンク・埋め込みURLの候補キー用に、クエリと文末の句読点を取り除く。"""
    return url.split("?")[0].rstrip(").,")


def _seen_from_items(items):
    """既存 index から「取得済み」キーを復元する。

    候補キーは添付が message_id:filename、直リンク・埋め込みが
    message_id:URL で、index の filename だけでは後者を復元できない
    （frozen で読み直したときに既存ファイル判定で重複 item が増えていた）。
    そのため、本文URLから直リンクキーを、保存ファイル名（キーの digest から
    決まるので埋め込みでも一致する）から file:<name> キーも入れる。
    """
    seen = set()
    for i in items:
        if not isinstance(i, dict):
            continue
        mid = i.get("message_id")
        seen.add(f"{mid}:{i.get('filename')}")
        for url in i.get("source_urls") or []:
            clean = _clean_url(url)
            if pathlib.Path(clean).suffix.lower() in MEDIA_EXTS:
                seen.add(f"{mid}:{clean}")
        name = pathlib.PurePosixPath(str(i.get("file") or "")).name
        if name:
            seen.add("file:" + name)
    return seen


async def process_message(msg, channel, items, seen, stats, dl=None, state=None):
    """1件のメッセージのメディアを保存する。

    再試行する価値のある失敗（タイムアウト・5xx・切断など）があれば True を返す。
    404・サイズ超過・内部アドレス宛のような恒久的な失敗はスキップするだけで False のまま。
    """
    dl = dl or _download_async
    if state is None:
        state = {}
    need_retry = False
    cdir = channel_dir(channel)
    content = msg.content or ""
    source_urls = URL_RE.findall(content)
    candidates = []  # (key, filename, download_url, label, ext)
    for att in msg.attachments:
        ext = pathlib.Path(att.filename).suffix.lower()
        if ext in MEDIA_EXTS:
            candidates.append((f"{msg.id}:{att.filename}", att.filename, att.url, att.filename, ext))
    # 本文中の直リンクと埋め込みメディアも拾う
    urls = list(source_urls)
    for emb in msg.embeds:
        if emb.image and emb.image.url: urls.append(emb.image.url)
        if emb.video and emb.video.url: urls.append(emb.video.url)
        if emb.thumbnail and emb.thumbnail.url: urls.append(emb.thumbnail.url)
    for url in urls:
        clean = _clean_url(url)
        ext = pathlib.Path(clean).suffix.lower()
        if ext in MEDIA_EXTS:
            candidates.append((f"{msg.id}:{clean}", pathlib.Path(clean).name, url, clean[:80], ext))
    for key, filename, url, label, ext in candidates:
        digest = hashlib.sha1(key.encode()).hexdigest()[:12]
        name = f"{digest}{ext}"
        # file:<name> は、index から候補キーを復元できない埋め込み等の照合用
        if key in seen or "file:" + name in seen:
            continue
        dest = MEDIA / cdir / name
        try:
            dest.parent.mkdir(parents=True, exist_ok=True)
        except OSError as e:
            print(f"  skip {label}: {e}（次回再試行します）", flush=True)
            need_retry = True
            continue
        if _failure_count(state, key) >= MAX_TRANSIENT_FAILURES and not dest.exists():
            # 過去に上限まで失敗したものは試さずに飛ばす（state を手で戻しても再び止まらない。
            # 再挑戦したい場合は state.json の __fail__: エントリを消す）。
            # ただしファイルが存在すれば下で item を復旧する（手動で置いた場合など）
            print(f"  skip {label}: {MAX_TRANSIENT_FAILURES}回失敗したため諦めます", flush=True)
            continue
        try:
            if not dest.exists():
                await dl(url, dest)
        except PermanentDownloadError as e:
            state.pop("__fail__:" + key, None)
            print(f"  skip {label}: {e}", flush=True)
            continue
        except Exception as e:
            # DNS失敗・証明書エラー等は一時的な失敗として数える（回線断でも同じエラーになるため
            # 即・恒久にはしない）。上限に達したら恒久扱いにして読み取り位置を進める
            count = _failure_count(state, key) + 1
            state["__fail__:" + key] = str(count)
            if count >= MAX_TRANSIENT_FAILURES:
                print(f"  skip {label}: {e}（{count}回失敗したため諦めます）", flush=True)
            else:
                print(f"  skip {label}: {e}（次回再試行します {count}/{MAX_TRANSIENT_FAILURES}）", flush=True)
                need_retry = True
            continue
        state.pop("__fail__:" + key, None)
        items.append({
            "message_id": str(msg.id), "filename": filename,
            "file": f"media/{cdir}/{name}", "channel": channel.name,
            "author": str(msg.author), "created_at": msg.created_at.isoformat(),
            "content": content[:2000], "source_urls": source_urls,
        })
        seen.add(key)
        seen.add("file:" + name)
        stats["added"] += 1
    return need_retry


async def scan_channel(channel, state, items, seen, stats, dl=None):
    """チャンネルを古い順に走査する。

    再試行が必要な失敗があったら、そのメッセージの手前までしか state を進めない。
    次回はそこから読み直す（取得済みは seen で重複しない）。失敗の有無を返す。
    """
    after_id = state.get(str(channel.id))
    after = discord.Object(id=int(after_id)) if after_id else None
    last_id = after_id
    frozen = False
    async for msg in channel.history(limit=None, oldest_first=True, after=after):
        stats["scanned"] += 1
        stats["attach_seen"] += len(msg.attachments)
        stats["embed_seen"] += len(msg.embeds)
        if stats["scanned"] % 500 == 0:
            print(f"  {stats['scanned']} messages, {stats['added']} added", flush=True)
        if await process_message(msg, channel, items, seen, stats, dl, state):
            frozen = True
        if not frozen:
            last_id = str(msg.id)
    if last_id:
        state[str(channel.id)] = last_id
    return frozen


def _migrate_legacy(items):
    """旧形式 media/<file> を media/<channel>/<file> へ移行する。

    index.json の file はそのまま信用しない。'../.env' のような値で
    ギャラリーの外のファイルを中へ移動できてしまうため、media/ 直下の
    安全なファイル名のときだけ移行する。
    """
    for i in items:
        if not isinstance(i, dict):
            continue
        parts = str(i.get("file") or "").split("/")
        if len(parts) != 2 or parts[0] != "media":
            continue
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", parts[1]) or ".." in parts[1]:
            continue
        new_rel = f"media/{_safe_name(i.get('channel'))}/{parts[1]}"
        old_p, new_p = OUT / i["file"], OUT / new_rel
        if old_p.exists() and not new_p.exists():
            new_p.parent.mkdir(parents=True, exist_ok=True)
            old_p.rename(new_p)
        i["file"] = new_rel


def _proxy_env_set(env=None):
    """プロキシ環境変数が設定されているか（ダウンロードでは使わないので警告用）。"""
    names = {"http_proxy", "https_proxy", "all_proxy"}
    if any(k.lower() in names and v for k, v in os.environ.items()):
        return True
    return bool(env) and any(k.lower() in names and v for k, v in env.items())


async def main():
    global MISSKEY_HOSTS, TZ_OFFSET_HOURS
    env = load_env()
    token = env.get("DISCORD_TOKEN") or os.environ.get("DISCORD_TOKEN", "")
    channel_ids = _int_list(env.get("CHANNEL_IDS"), "CHANNEL_IDS")
    guild_ids = _int_list(env.get("GUILD_IDS"), "GUILD_IDS")
    if not token or not (channel_ids or guild_ids):
        raise SystemExit(".env に DISCORD_TOKEN と CHANNEL_IDS か GUILD_IDS を設定してください")
    MISSKEY_HOSTS = {"misskey.io"} | {h.strip().lower() for h in (env.get("MISSKEY_HOSTS") or "").split(",") if h.strip()}
    try:
        TZ_OFFSET_HOURS = float(env.get("TZ_OFFSET_HOURS") or 9)
        if not -14 <= TZ_OFFSET_HOURS <= 14:
            raise ValueError
    except ValueError:
        raise SystemExit(".env の TZ_OFFSET_HOURS は -14〜14 の数字で書いてください（例: 9）")
    force_enrich = (env.get("REENRICH") or "").lower() in ("1", "true", "yes")
    if _proxy_env_set(env):
        # プロキシ経由だとプロキシ側で名前解決され公開アドレス検査を素通りできるため使わない。
        # プロキシ必須のネットワークではメディア取得が失敗し続けるので、先に知らせる
        print("警告: プロキシ環境変数が設定されていますが、ダウンロードはSSRF対策のため"
              "プロキシを使いません。プロキシ必須のネットワークではメディアを取得できません", flush=True)

    MEDIA.mkdir(parents=True, exist_ok=True)
    index_path = OUT / "index.json"
    state_path = OUT / "state.json"
    items = _load_json(index_path, [])
    state = _load_json(state_path, {})
    if not isinstance(items, list) or not isinstance(state, dict):
        raise SystemExit("gallery/index.json か state.json の形式が壊れています。退避または削除してから再実行してください")
    # 直リンク・埋め込みの候補キーも含めて復元する（filename だけだと重複する）
    seen = _seen_from_items(items)

    intents = discord.Intents.default()
    intents.message_content = True  # 要: Developer PortalでMessage Content IntentをON
    client = discord.Client(intents=intents)

    def checkpoint():
        _write_json_atomic(index_path, items, indent=1)

    def save_state():
        _write_json_atomic(state_path, state)

    failed = False

    async def export_all():
        nonlocal failed
        stats = {"added": 0, "scanned": 0, "attach_seen": 0, "embed_seen": 0}
        _migrate_legacy(items)
        channels = []
        for gid in guild_ids:
            guild = client.get_guild(gid)
            if guild is None:
                print(f"guild {gid} not found (botが参加してるサーバーか確認)")
                continue
            before = len(channels)
            for ch in list(guild.text_channels) + list(getattr(guild, "forums", [])):
                if ch.permissions_for(guild.me).read_message_history:
                    if hasattr(ch, "history"):
                        channels.append(ch)
                    channels.extend(ch.threads)
                    try:
                        async for th in ch.archived_threads(limit=None):
                            channels.append(th)
                    except Exception as e:
                        print(f"  archived threads skipped for #{ch.name}: {e}", flush=True)
            print(f"{guild.name}: {len(channels) - before} channels")
        for cid in channel_ids:
            channel = client.get_channel(cid)
            if channel is None:
                print(f"channel {cid} not found (botが参加してるサーバーか確認)")
                continue
            channels.append(channel)
        channels = list({c.id: c for c in channels}.values())  # GUILD_IDS と CHANNEL_IDS の重複を除く
        print(f"channels: {len(channels)}", flush=True)
        for channel in channels:
            print(f"scanning #{channel.name} ...", flush=True)
            try:
                frozen = await scan_channel(channel, state, items, seen, stats)
            except discord.Forbidden:
                print(f"  skip #{channel.name}: 権限がありません（View Channel / Read Message History を確認）", flush=True)
                failed = True
                continue
            except discord.HTTPException as e:
                print(f"  skip #{channel.name}: {e}", flush=True)
                failed = True
                continue
            if frozen:
                print("  一部の取得に失敗したため、次回はその位置から再試行します", flush=True)
            checkpoint()   # 先に収集結果を保存してから、
            save_state()   # 読み取り位置を進める（途中で落ちても取りこぼさない）
        items.sort(key=lambda i: i["created_at"], reverse=True)
        checkpoint()  # enrich前に保存（中断しても収集分は残る）
        await asyncio.to_thread(enrich, items, checkpoint, force_enrich)
        checkpoint()
        await asyncio.to_thread(write_html, items)
        print(f"scanned {stats['scanned']} messages, attachments {stats['attach_seen']}, embeds {stats['embed_seen']}")
        print(f"done: {stats['added']} added, {len(items)} total -> gallery/index.html")

    _ran = False

    @client.event
    async def on_ready():
        nonlocal _ran, failed
        if _ran:
            return
        _ran = True
        try:
            await export_all()
        except Exception:
            logging.exception("エクスポート中にエラーが発生しました")
            failed = True
        finally:
            await client.close()

    try:
        await client.start(token)
    except discord.LoginFailure:
        raise SystemExit("Discordのトークンが無効です。.env の DISCORD_TOKEN を確認してください")
    except discord.PrivilegedIntentsRequired:
        raise SystemExit("Developer Portal で Message Content Intent をONにしてください")
    if failed:
        raise SystemExit(1)


API_HOSTS = {"danbooru.donmai.us", "www.pixiv.net", "public.api.bsky.app"}


def _check_api_url(url):
    """enrich の問い合わせ先は、既知のAPIホスト（+許可したMisskey）だけに限る。

    リダイレクト先も同じ検査を通すので、API側のオープンリダイレクト等で
    任意の公開ホストへ問い合わせさせられることはない。
    """
    parts = urllib.parse.urlparse(url)
    if parts.scheme != "https" or (parts.hostname or "").lower() not in API_HOSTS | MISSKEY_HOSTS:
        raise PermanentDownloadError(f"api host blocked: {parts.hostname or '(none)'}")
    _check_url(url)


def _get_json(url, data=None, headers=None):
    h = {"User-Agent": "Mozilla/5.0 discord-gallery/0.4"}
    if headers: h.update(headers)
    body = json.dumps(data).encode() if data is not None else None
    if body: h["Content-Type"] = "application/json"
    _check_api_url(url)
    req = urllib.request.Request(url, data=body, headers=h)
    started = time.monotonic()
    chunks, total = [], 0
    with _build_opener(_check_api_url).open(req, timeout=30) as r:
        while True:
            chunk = r.read(1024 * 64)
            if not chunk:
                break
            if time.monotonic() - started > JSON_DEADLINE:
                raise TimeoutError("json deadline exceeded")
            total += len(chunk)
            if total > MAX_JSON_BYTES:
                raise ValueError("response too large")
            chunks.append(chunk)
    return json.loads(b"".join(chunks))


SNS_RE = re.compile(
    r"https?://(?:x\.com|twitter\.com|www\.pixiv\.net|pixiv\.net|bsky\.app|"
    r"misskey\.io|[\w-]+\.misskey\.[\w.]+|fanbox\.cc|www\.fantia\.jp|fantia\.jp|"
    r"skeb\.jp|booth\.pm|[\w-]+\.booth\.pm)/[^\s<>\"')]+")

def _sns_from_text(text):
    return SNS_RE.findall(text or "")


def _clean_artist_url(url):
    """外部API由来の作家URLを、ギャラリーのリンクとして安全なものだけに絞る。

    javascript: 等のスキーム、認証情報付き（https://x.com@evil.example のような
    ホスト偽装）、バックスラッシュ（ブラウザが / と解釈してホストが変わる）を弾く。
    """
    if not isinstance(url, str) or not url or len(url) > 2048:
        return None
    if any(c in url for c in "\\ \t\r\n") or any(ord(c) < 0x20 for c in url):
        return None
    parts = urllib.parse.urlparse(url)
    if parts.scheme not in ("http", "https") or not parts.hostname:
        return None
    if parts.username or parts.password:
        return None
    return url

def enrich(items, checkpoint=None, force=False):
    """Danbooru/Pixiv/Misskey/Bluesky/Xからタグと作家SNSを取得（取得済みスキップ）"""
    import time
    done = 0
    for i in items:
        if "source_urls" not in i:
            i["source_urls"] = re.findall(r"https?://[^\s<>]+", i.get("content") or "")
        if i.get("enriched_v") == 4 and not force:
            continue
        i.setdefault("tags", []); i.setdefault("artist", ""); i.setdefault("artist_urls", [])
        failed = False
        # X等のハッシュタグは本文から
        for tag in re.findall(r"#([^\s#]+)", i.get("content") or ""):
            if tag not in i["tags"]:
                i["tags"].append(tag)
        for url in i["source_urls"]:
            try:
                m = re.search(r"danbooru\.donmai\.us/posts/(\d+)", url)
                if m and not i.get("danbooru_id"):
                    data = _get_json(f"https://danbooru.donmai.us/posts/{m.group(1)}.json")
                    i["tags"] += [t for t in (data.get("tag_string") or "").split() if t not in i["tags"]]
                    i["danbooru_id"] = data.get("id")
                    if data.get("tag_string_artist"):
                        i["artist"] = data["tag_string_artist"].split()[0]
                        q = urllib.parse.quote(i["artist"])
                        for a in _get_json(f"https://danbooru.donmai.us/artists.json?search[name]={q}"):
                            for u in a.get("urls") or []:
                                if not u.get("is_deleted") and u["url"] not in i["artist_urls"]:
                                    i["artist_urls"].append(u["url"])
                    time.sleep(0.5); continue
                m = re.search(r"pixiv\.net/(?:en/)?artworks/(\d+)", url)
                if m:
                    data = _get_json(f"https://www.pixiv.net/ajax/illust/{m.group(1)}",
                                     headers={"Referer": "https://www.pixiv.net/"})
                    body = data.get("body") or {}
                    for t in (body.get("tags") or {}).get("tags") or []:
                        name = t.get("tag")
                        if name and name not in i["tags"]:
                            i["tags"].append(name)
                    uid = body.get("userId")
                    if uid and str(uid).isdigit():
                        i["artist_urls"].append(f"https://www.pixiv.net/users/{uid}")
                        prof = _get_json(f"https://www.pixiv.net/ajax/user/{uid}?full=1",
                                         headers={"Referer": "https://www.pixiv.net/"})
                        pbody = prof.get("body") or {}
                        for key in ("webpage", "comment"):
                            i["artist_urls"] += _sns_from_text(pbody.get(key) or "")
                        social = pbody.get("social") or {}
                        for v in social.values():
                            if isinstance(v, dict) and v.get("url"):
                                i["artist_urls"].append(v["url"])
                    time.sleep(0.5); continue
                m = re.search(r"https://([\w.-]+)/notes/([\w]+)", url)
                if m and m.group(1).lower() in MISSKEY_HOSTS:
                    host, note_id = m.group(1), m.group(2)
                    note = _get_json(f"https://{host}/api/notes/show", {"noteId": note_id})
                    for tag in note.get("tags") or []:
                        if tag not in i["tags"]:
                            i["tags"].append(tag)
                    user = note.get("user") or {}
                    if re.fullmatch(r"[\w.-]+", user.get("username") or "") and user.get("id"):
                        i["artist_urls"].append(f"https://{host}/@{user['username']}")
                        prof = _get_json(f"https://{host}/api/users/show", {"userId": user["id"]})
                        for f in prof.get("fields") or []:
                            i["artist_urls"] += _sns_from_text(f.get("value") or "")
                        i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    time.sleep(0.5); continue
                m = re.search(r"bsky\.app/profile/([A-Za-z0-9._:-]+)/post/([\w]+)", url)
                if m:
                    handle = m.group(1)
                    i["artist_urls"].append(f"https://bsky.app/profile/{handle}")
                    prof = _get_json("https://public.api.bsky.app/xrpc/app.bsky.actor.getProfile"
                                     f"?actor={urllib.parse.quote(handle)}")
                    i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    for tag in re.findall(r"#([^\s#]+)", prof.get("description") or ""):
                        pass
                    time.sleep(0.5); continue
                m = re.search(r"(?:x|twitter)\.com/([A-Za-z0-9_]{1,15})/status/", url)
                if m and m.group(1) not in ("i", "home", "search"):
                    u = f"https://x.com/{m.group(1)}"
                    if u not in i["artist_urls"]:
                        i["artist_urls"].append(u)
            except Exception as e:
                failed = True
                print(f"  enrich skip {url[:70]}: {e}", flush=True)
        # 発見したSNSプロフィール欄も調べ、別SNSリンクを辿る（1階層）。
        # 外部API由来のURLが大量にあっても問い合わせが際限なく増えないよう件数を絞る
        for u in list(i["artist_urls"])[:50]:
            try:
                m = re.search(r"bsky\.app/profile/([A-Za-z0-9._:-]+)", u)
                if m:
                    prof = _get_json("https://public.api.bsky.app/xrpc/app.bsky.actor.getProfile"
                                     f"?actor={urllib.parse.quote(m.group(1))}")
                    i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    continue
                m = re.search(r"pixiv\.net/users/(\d+)", u)
                if m:
                    prof = _get_json(f"https://www.pixiv.net/ajax/user/{m.group(1)}?full=1",
                                     headers={"Referer": "https://www.pixiv.net/"})
                    pbody = prof.get("body") or {}
                    for key in ("webpage", "comment", "name"):
                        i["artist_urls"] += _sns_from_text(pbody.get(key) or "")
                    for v in (pbody.get("social") or {}).values():
                        if isinstance(v, dict) and v.get("url"):
                            i["artist_urls"].append(v["url"])
                    continue
                m = re.search(r"https://([\w.-]+)/@([\w.-]+)", u)
                if m and m.group(1).lower() in MISSKEY_HOSTS:
                    host, username = m.group(1), m.group(2)
                    prof = _get_json(f"https://{host}/api/users/show", {"username": username})
                    for f in prof.get("fields") or []:
                        i["artist_urls"] += _sns_from_text(f.get("value") or "")
                    i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    continue
            except Exception as e:
                failed = True
                print(f"  profile scan skip {u[:70]}: {e}", flush=True)
        i["artist_urls"] = list(dict.fromkeys(
            u for u in (_clean_artist_url(u) for u in i["artist_urls"]) if u))[:50]
        i["tags"] = list(dict.fromkeys(t for t in i["tags"] if isinstance(t, str)))[:200]
        if not failed:
            i["enriched_v"] = 4  # 失敗分は次回再試行（成功扱いにしない）
        done += 1
        if checkpoint and done % 50 == 0:
            checkpoint()
            print(f"  enrich checkpoint: {done} items saved", flush=True)

def write_html(items):
    from collections import Counter
    channels = Counter(i["channel"] for i in items)
    n_img = sum(1 for i in items if not i["file"].endswith((".mp4", ".webm", ".mov")))
    n_vid = len(items) - n_img
    cards = []
    for idx, i in enumerate(items):
        f = html.escape(i["file"]); cap = html.escape(i["content"] or i["filename"])
        try:
            date = html.escape((datetime.fromisoformat(i["created_at"]) + timedelta(hours=TZ_OFFSET_HOURS)).strftime("%Y-%m-%d"))
        except Exception:
            date = html.escape(i["created_at"][:10])
        ch = html.escape(i["channel"])
        author = html.escape(i["author"])
        tags_text = html.escape(" ".join(i.get("tags") or []))
        kind = "video" if f.endswith((".mp4", ".webm", ".mov")) else "image"
        if kind == "video":
            media = f'<video src="{f}" controls preload="metadata"></video>'
        else:
            media = f'<img src="{f}" loading="lazy" alt="{cap}">'
        cards.append(
            f'<figure class="card" data-index="{idx}" data-kind="{kind}" data-channel="{ch}" data-text="{cap} {author} {ch} {tags_text}">'
            f'<div class="card-head"><span class="author">{author}</span>'
            f'<span class="chan">#{ch}</span></div>{media}'
            f'<figcaption>{cap}<br><small>{date}</small></figcaption></figure>')
    chan_links = "".join(
        f'<button class="nav-item chan-item" data-channel="{html.escape(c)}">'
        f'# {html.escape(c)} <span class="count">{n}</span></button>'
        for c, n in channels.most_common())
    page = f"""<!DOCTYPE html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' file: data:; media-src 'self' file:; connect-src 'none'; base-uri 'none'; form-action 'none'">
<title>Discord Gallery</title><style>
*{{box-sizing:border-box}}body{{background:#0f1117;color:#e6e9f0;font-family:"Segoe UI","Yu Gothic UI",sans-serif;margin:0}}
header{{position:sticky;top:0;z-index:60;display:flex;align-items:center;gap:16px;padding:10px 20px;background:#14171f;border-bottom:1px solid #262c39}}
#burger{{background:none;border:none;color:#e6e9f0;font-size:22px;cursor:pointer;padding:4px 8px}}
.tabs{{display:flex;gap:6px}}
.tab{{background:none;border:none;color:#9aa4b5;font-size:15px;padding:8px 14px;border-radius:8px;cursor:pointer}}
.tab.active{{color:#fff;background:#262c39}}
#search{{flex:1;max-width:520px;margin-left:auto;background:#1b1e26;border:1px solid #333a4a;border-radius:8px;color:#e6e9f0;padding:9px 14px}}
#sidebar{{position:fixed;top:0;left:0;bottom:0;width:280px;background:#171a21;z-index:70;transform:translateX(-100%);transition:transform .25s;padding:18px 14px;overflow-y:auto}}
#sidebar.open{{transform:none;box-shadow:8px 0 32px rgba(0,0,0,.5)}}
#overlay{{position:fixed;inset:0;background:rgba(0,0,0,.55);z-index:65;display:none}}
#overlay.open{{display:block}}
.side-title{{color:#9aa4b5;font-size:12px;letter-spacing:.08em;margin:18px 8px 8px}}
.nav-item{{display:flex;justify-content:space-between;align-items:center;width:100%;background:none;border:none;color:#e6e9f0;text-align:left;font-size:15px;padding:10px 12px;border-radius:8px;cursor:pointer}}
.nav-item:hover,.nav-item.active{{background:#262c39}}
.count{{color:#9aa4b5;font-size:12px}}
main{{max-width:1500px;margin:0 auto;padding:24px 20px}}
.grid{{columns:4 300px;column-gap:18px}}
.card{{break-inside:avoid;margin:0 0 18px;background:#171a21;border:1px solid #22262f;border-radius:14px;padding:14px}}
.card-head{{display:flex;justify-content:space-between;gap:8px;margin-bottom:10px;font-size:13px}}
.author{{font-weight:600}}.chan{{color:#9aa4b5}}
img,video{{width:100%;border-radius:10px;display:block}}
figcaption{{font-size:13px;margin-top:10px;word-break:break-all}}
small{{color:#9aa4b5}}
.hidden{{display:none!important}}
.card{{cursor:pointer}}
#detail{{position:fixed;left:0;right:0;bottom:0;top:57px;z-index:40;background:#0f1117;overflow-y:auto;display:none}}
#detail.open{{display:block}}
.detail-wrap{{max-width:1280px;margin:0 auto;padding:32px 48px;display:grid;grid-template-columns:1fr 360px;gap:24px}}
@media(max-width:900px){{.detail-wrap{{grid-template-columns:1fr}}}}
.detail-media img,.detail-media video{{width:100%;border-radius:12px}}
.panel{{background:#171a21;border:1px solid #22262f;border-radius:14px;padding:16px;margin-bottom:16px}}
.panel h3{{margin:0 0 12px;font-size:14px;color:#9aa4b5}}
.src-link{{display:block;color:#7aa7f0;text-decoration:none;word-break:break-all;margin:6px 0;font-size:13px}}
.src-link:hover{{text-decoration:underline}}
.tag{{display:inline-block;background:#262c39;color:#c9d1e0;border:none;border-radius:999px;padding:4px 10px;margin:3px;font-size:12px;cursor:pointer}}
.tag:hover{{background:#2f4a73;color:#fff}}
#detail-close{{display:block;margin:14px auto 0 0;background:#262c39;color:#fff;border:none;border-radius:8px;padding:8px 16px;cursor:pointer}}
.related{{display:grid;grid-template-columns:repeat(4,1fr);gap:10px}}
.related img{{width:100%;height:110px;object-fit:cover;border-radius:8px;cursor:pointer}}
.detail-media img{{cursor:zoom-in}}
#lightbox{{position:fixed;inset:0;z-index:50;background:rgba(0,0,0,.82);display:none;align-items:center;justify-content:center}}
#lightbox.open{{display:flex}}
#lightbox img{{max-width:94vw;max-height:94vh;object-fit:contain}}
#lightbox-close{{position:absolute;top:16px;right:16px;background:#000;color:#fff;border:none;border-radius:50%;width:40px;height:40px;font-size:18px;cursor:pointer}}
.sns-row{{display:flex;flex-wrap:wrap;gap:8px}}
.sns-link{{background:#262c39;color:#e6e9f0;text-decoration:none;border-radius:8px;padding:6px 12px;font-size:13px}}
.sns-link:hover{{background:#2f4a73}}
</style></head><body>
<header>
<button id="burger" aria-label="menu">&#9776;</button>
<nav class="tabs">
<button class="tab active" data-kind="all">すべて ({len(items)})</button>
<button class="tab" data-kind="image">画像 ({n_img})</button>
<button class="tab" data-kind="video">動画 ({n_vid})</button>
</nav>
<input id="search" type="search" placeholder="キャプション・作者・チャンネルで検索...">
</header>
<div id="overlay"></div>
<aside id="sidebar">
<div class="side-title">メニュー</div>
<button class="nav-item active" id="home">&#8962; ホーム <span class="count">{len(items)}</span></button>
<div class="side-title">Discordチャンネル</div>
{chan_links}
</aside>
<main><div class="grid">{''.join(cards)}</div></main>
<div id="detail"><div class="detail-wrap">
<div><div class="detail-media" id="detail-media"></div>
<button id="detail-close">&#8592; 戻る</button></div>
<div>
<div class="panel" id="detail-meta"></div>
<div class="panel"><h3>投稿者のSNS</h3><div class="sns-row" id="detail-sns"></div></div>
<div class="panel"><h3>ソースリンク</h3><div id="detail-sources"></div></div>
<div class="panel"><h3>タグ (Danbooru)</h3><div id="detail-tags"></div></div>
<div class="panel"><h3 id="detail-works-title">作品一覧</h3><div class="related" id="detail-works"></div></div>
<div class="panel"><h3>関連作品（同じチャンネル）</h3><div class="related" id="detail-related"></div></div>
</div></div></div>
<div id="lightbox"><button id="lightbox-close">&#10005;</button><img id="lightbox-img"></div>
<script>const ITEMS={json.dumps(items, ensure_ascii=False).replace('<', chr(92)+'u003c').replace('>', chr(92)+'u003e').replace('&', chr(92)+'u0026').replace(chr(0x2028), chr(92)+'u2028').replace(chr(0x2029), chr(92)+'u2029')};</script>
<script>
const sidebar=document.getElementById('sidebar'),overlay=document.getElementById('overlay');
const toggle=o=>{{sidebar.classList.toggle('open',o);overlay.classList.toggle('open',o)}};
document.getElementById('burger').onclick=()=>toggle(true);
overlay.onclick=()=>toggle(false);
let kind='all',channel='',query='';
function apply(){{
  document.querySelectorAll('.card').forEach(c=>{{
    const ok=(kind==='all'||c.dataset.kind===kind)
      &&(!channel||c.dataset.channel===channel)
      &&(!query||c.dataset.text.toLowerCase().includes(query));
    c.classList.toggle('hidden',!ok);
  }});
}}
document.querySelectorAll('.tab').forEach(t=>t.onclick=()=>{{
  document.querySelectorAll('.tab').forEach(x=>x.classList.remove('active'));
  t.classList.add('active');kind=t.dataset.kind;apply();
}});
document.getElementById('home').onclick=e=>{{
  channel='';document.querySelectorAll('.chan-item').forEach(x=>x.classList.remove('active'));
  e.currentTarget.classList.add('active');toggle(false);apply();
}};
document.querySelectorAll('.chan-item').forEach(b=>b.onclick=()=>{{
  channel=b.dataset.channel;
  document.querySelectorAll('.chan-item').forEach(x=>x.classList.remove('active'));
  document.getElementById('home').classList.remove('active');
  b.classList.add('active');toggle(false);apply();
}});
document.getElementById('search').oninput=e=>{{query=e.target.value.toLowerCase();apply()}};
const detail=document.getElementById('detail');
function esc(s){{const d=document.createElement('div');d.textContent=s||'';return d.innerHTML.replace(/"/g,'&quot;').replace(/'/g,'&#39;')}}
function openDetail(idx){{
  const i=ITEMS[idx];if(!i)return;
  const isVid=/[.](mp4|webm|mov)$/.test(i.file);
  document.getElementById('detail-media').innerHTML=isVid
    ?'<video src="'+esc(i.file)+'" controls autoplay></video>'
    :'<img src="'+esc(i.file)+'">';
  document.getElementById('detail-meta').innerHTML=
    '<h3>'+esc(i.author)+'</h3><div>#'+esc(i.channel)+'</div>'
    +'<div style="color:#9aa4b5;font-size:13px;margin-top:6px">'+esc(i.created_at.slice(0,10))+'</div>'
    +'<p style="word-break:break-all">'+esc(i.content||i.filename)+'</p>';
  const snsName=u=>{{
    let h='';try{{h=new URL(u).hostname.toLowerCase()}}catch(e){{return u}}
    const is=(...ds)=>ds.some(d=>h===d||h.endsWith('.'+d));
    if(is('x.com','twitter.com'))return 'X';
    if(is('bsky.app'))return 'Bluesky';
    if(is('pixiv.net'))return 'Pixiv';
    if(is('fanbox.cc'))return 'FANBOX';
    if(is('fantia.jp'))return 'Fantia';
    if(is('skeb.jp'))return 'Skeb';
    if(is('youtube.com','youtu.be'))return 'YouTube';
    if(is('nicovideo.jp'))return 'ニコニコ';
    if(is('booth.pm'))return 'BOOTH';
    if(/(^|[.])misskey[.]|(^|[.])(mstdn|mastodon|fedibird)[.]/.test(h))return 'Misskey/Fediverse';
    return h;
  }};
  const sns=[...(i.artist_urls||[])];
  (i.source_urls||[]).forEach(u=>{{
    const m=u.match(/https?:[/][/](?:x|twitter)[.]com[/]([A-Za-z0-9_]{{1,15}})(?:[/]|$)/);
    if(m&&!['i','home','search'].includes(m[1]))sns.push('https://x.com/'+m[1]);
  }});
  const snsUniq=[...new Set(sns)].filter(u=>{{try{{return ['http:','https:'].includes(new URL(u).protocol)}}catch(e){{return false}}}});
  document.getElementById('detail-sns').innerHTML=snsUniq.length
    ?snsUniq.map(u=>'<a class="sns-link" href="'+esc(u)+'" target="_blank" rel="noopener noreferrer">'+esc(snsName(u))+'</a>').join('')
    :'<span style="color:#9aa4b5">取得できず（Danbooru作家情報なし）</span>';
  const works=ITEMS.map((x,j)=>[x,j]).filter(([x,j])=>j!==idx&&i.artist&&x.artist===i.artist&&!/[.](mp4|webm|mov)$/.test(x.file));
  document.getElementById('detail-works-title').textContent=
    '作品一覧'+(i.artist?'（'+i.artist+' / '+works.length+'件）':'');
  document.getElementById('detail-works').innerHTML=works.length
    ?works.slice(0,12).map(([x,j])=>'<img src="'+esc(x.file)+'" data-idx="'+j+'" loading="lazy">').join('')
    :'<span style="color:#9aa4b5">同じ作家の他作品なし</span>';
  document.querySelectorAll('#detail-works img').forEach(im=>im.onclick=()=>openDetail(+im.dataset.idx));
  const dm=document.querySelector('#detail-media img');
  if(dm)dm.onclick=()=>{{
    document.getElementById('lightbox-img').src=i.file;
    document.getElementById('lightbox').classList.add('open');
  }};
  const src=(i.source_urls||[]).filter(u=>{{try{{return ['http:','https:'].includes(new URL(u).protocol)}}catch(e){{return false}}}});
  document.getElementById('detail-sources').innerHTML=src.length
    ?src.map(u=>'<a class="src-link" href="'+esc(u)+'" target="_blank" rel="noopener noreferrer">'+esc(u)+'</a>').join('')
    :'<span style="color:#9aa4b5">なし</span>';
  const tags=i.tags||[];
  document.getElementById('detail-tags').innerHTML=tags.length
    ?tags.map(t=>'<button class="tag" data-tag="'+esc(t)+'">'+esc(t)+'</button>').join('')
    :'<span style="color:#9aa4b5">タグなし（Danbooruソースのみ取得）</span>';
  document.querySelectorAll('#detail-tags .tag').forEach(b=>b.onclick=()=>{{
    closeDetail();const sb=document.getElementById('search');
    sb.value=b.dataset.tag;query=b.dataset.tag.toLowerCase();apply();
  }});
  const rel=ITEMS.map((x,j)=>[x,j]).filter(([x,j])=>j!==idx&&x.channel===i.channel&&!/[.](mp4|webm|mov)$/.test(x.file)).slice(0,8);
  document.getElementById('detail-related').innerHTML=rel.map(([x,j])=>'<img src="'+esc(x.file)+'" data-idx="'+j+'" loading="lazy">').join('');
  document.querySelectorAll('#detail-related img').forEach(im=>im.onclick=()=>openDetail(+im.dataset.idx));
  detail.classList.add('open');detail.scrollTop=0;
}}
function closeDetail(){{detail.classList.remove('open');
  document.getElementById('detail-media').innerHTML='';}}
document.getElementById('detail-close').onclick=closeDetail;
document.addEventListener('keydown',e=>{{if(e.key==='Escape'){{
  document.getElementById('lightbox').classList.remove('open');closeDetail();
}}}});
document.getElementById('lightbox').onclick=()=>
  document.getElementById('lightbox').classList.remove('open');
document.querySelectorAll('.card').forEach(c=>c.onclick=e=>{{
  if(e.target.tagName==='VIDEO')return;
  openDetail(+c.dataset.index);
}});
</script></body></html>"""
    (OUT / "index.html").write_text(page, encoding="utf-8")

if __name__ == "__main__":
    asyncio.run(main())
