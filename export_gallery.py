"""Discordサーバーの保存メディアをローカルギャラリー化する。
使い方:
  1. .env に DISCORD_TOKEN=... と CHANNEL_IDS=123,456 を書く
  2. python export_gallery.py
  3. gallery/index.html を開く（または python -m http.server で配信）
"""
import asyncio, hashlib, html, json, logging, os, pathlib, re
import discord

logging.basicConfig(level=logging.WARNING)

ROOT = pathlib.Path(__file__).parent
OUT = ROOT / "gallery"
MEDIA = OUT / "media"
MEDIA_EXTS = {".png", ".jpg", ".jpeg", ".gif", ".webp", ".mp4", ".webm", ".mov"}

def channel_dir(channel):
    """チャンネル名をフォルダ名に使える形にする"""
    safe = re.sub(r'[\\/:*?"<>|]', "_", channel.name).strip().strip(".") or "channel"
    return safe

MAX_BYTES = 200 * 1024 * 1024
def download(url, dest):
    """サイズ上限付きダウンロード。LAN内/ローカル宛は拒否"""
    import ipaddress, urllib.parse, urllib.request
    host = urllib.parse.urlparse(url).hostname or ""
    if host in ("localhost",) or host.endswith(".local"):
        raise ValueError(f"local host blocked: {host}")
    try:
        ip = ipaddress.ip_address(host)
        if ip.is_private or ip.is_loopback or ip.is_link_local:
            raise ValueError(f"private IP blocked: {host}")
    except ValueError as e:
        if "blocked" in str(e):
            raise
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    total = 0
    with urllib.request.urlopen(req, timeout=60) as r, open(dest, "wb") as f:
        while True:
            chunk = r.read(1024 * 256)
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_BYTES:
                f.close(); dest.unlink(missing_ok=True)
                raise ValueError("file too large")
            f.write(chunk)

def load_env():
    env = {}
    p = ROOT / ".env"
    if p.exists():
        for line in p.read_text(encoding="utf-8").splitlines():
            if "=" in line and not line.startswith("#"):
                k, v = line.split("=", 1)
                env[k.strip()] = v.strip()
    return env

async def main():
    env = load_env()
    token = env.get("DISCORD_TOKEN") or os.environ.get("DISCORD_TOKEN", "")
    channel_ids = [int(x) for x in (env.get("CHANNEL_IDS") or "").split(",") if x.strip()]
    guild_ids = [int(x) for x in (env.get("GUILD_IDS") or "").split(",") if x.strip()]
    if not token or not (channel_ids or guild_ids):
        raise SystemExit(".env に DISCORD_TOKEN と CHANNEL_IDS か GUILD_IDS を設定してください")
    MEDIA.mkdir(parents=True, exist_ok=True)
    index_path = OUT / "index.json"
    items = json.loads(index_path.read_text(encoding="utf-8")) if index_path.exists() else []
    seen = {i["message_id"] + ":" + i["filename"] for i in items}

    intents = discord.Intents.default()
    intents.message_content = True  # 要: Developer PortalでMessage Content IntentをON
    client = discord.Client(intents=intents)

    _ran = False
    @client.event
    async def on_ready():
        nonlocal _ran
        if _ran:
            return
        _ran = True
        import urllib.request
        added = 0; scanned = 0; attach_seen = 0; embed_seen = 0
        # 旧形式 media/<file> を media/<channel>/<file> へ移行
        for i in items:
            parts = i["file"].split("/")
            if len(parts) == 2:
                safe = re.sub(r'[\\/:*?"<>|]', "_", i["channel"]).strip() or "channel"
                new_rel = f"media/{safe}/{parts[1]}"
                old_p, new_p = OUT / i["file"], OUT / new_rel
                if old_p.exists() and not new_p.exists():
                    new_p.parent.mkdir(parents=True, exist_ok=True)
                    old_p.rename(new_p)
                i["file"] = new_rel
        channels = []
        for gid in guild_ids:
            guild = client.get_guild(gid)
            if guild is None:
                print(f"guild {gid} not found (botが参加してるサーバーか確認)")
                continue
            for ch in list(guild.text_channels) + list(getattr(guild, "forums", [])):
                if ch.permissions_for(guild.me).read_message_history:
                    if hasattr(ch, "history"):
                        channels.append(ch)
                    channels.extend(ch.threads)
                    try:
                        async for th in ch.archived_threads(limit=None):
                            channels.append(th)
                    except Exception:
                        pass
            print(f"{guild.name}: {len(channels)} channels")
        for cid in channel_ids:
            channel = client.get_channel(cid)
            if channel is None:
                print(f"channel {cid} not found (botが参加してるサーバーか確認)")
                continue
            channels.append(channel)
        print(f"channels: {len(channels)}", flush=True)
        state_path = OUT / "state.json"
        state = json.loads(state_path.read_text(encoding="utf-8")) if state_path.exists() else {}
        for channel in channels:
            print(f"scanning #{channel.name} ...", flush=True)
            after_id = state.get(str(channel.id))
            after = discord.Object(id=int(after_id)) if after_id else None
            last_id = after_id
            async for msg in channel.history(limit=None, oldest_first=True, after=after):
                last_id = str(msg.id)
                scanned += 1; attach_seen += len(msg.attachments); embed_seen += len(msg.embeds)
                if scanned % 500 == 0:
                    print(f"  {scanned} messages, {added} added", flush=True)
                for att in msg.attachments:
                    ext = pathlib.Path(att.filename).suffix.lower()
                    if ext not in MEDIA_EXTS:
                        continue
                    key = f"{msg.id}:{att.filename}"
                    if key in seen:
                        continue
                    digest = hashlib.sha1(key.encode()).hexdigest()[:12]
                    name = f"{digest}{ext}"
                    cdir = channel_dir(channel)
                    dest = MEDIA / cdir / name
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    try:
                        if not dest.exists():
                            download(att.url, dest)
                    except Exception as e:
                        print(f"  skip attachment {att.filename}: {e}", flush=True)
                        continue
                    items.append({
                        "message_id": str(msg.id), "filename": att.filename,
                        "file": f"media/{cdir}/{name}", "channel": channel.name,
                        "author": str(msg.author), "created_at": msg.created_at.isoformat(),
                        "content": (msg.content or "")[:2000],
                        "source_urls": re.findall(r"https?://[^\s<>]+", msg.content or ""),
                    })
                    seen.add(key); added += 1
                # 本文中の直リンクと埋め込みメディアも拾う
                urls = re.findall(r"https?://[^\s<>]+", msg.content or "")
                for emb in msg.embeds:
                    if emb.image and emb.image.url: urls.append(emb.image.url)
                    if emb.video and emb.video.url: urls.append(emb.video.url)
                    if emb.thumbnail and emb.thumbnail.url: urls.append(emb.thumbnail.url)
                for url in urls:
                    clean = url.split("?")[0].rstrip(").,")
                    ext = pathlib.Path(clean).suffix.lower()
                    if ext not in MEDIA_EXTS:
                        continue
                    key = f"{msg.id}:{clean}"
                    if key in seen:
                        continue
                    digest = hashlib.sha1(key.encode()).hexdigest()[:12]
                    name = f"{digest}{ext}"
                    cdir = channel_dir(channel)
                    dest = MEDIA / cdir / name
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    try:
                        if not dest.exists():
                            download(url, dest)
                    except Exception as e:
                        print(f"  skip {clean[:80]}: {e}", flush=True)
                        continue
                    items.append({
                        "message_id": str(msg.id), "filename": pathlib.Path(clean).name,
                        "file": f"media/{cdir}/{name}", "channel": channel.name,
                        "author": str(msg.author), "created_at": msg.created_at.isoformat(),
                        "content": (msg.content or "")[:2000],
                        "source_urls": re.findall(r"https?://[^\s<>]+", msg.content or ""),
                    })
                    seen.add(key); added += 1
            if last_id:
                state[str(channel.id)] = last_id
        state_path.write_text(json.dumps(state), encoding="utf-8")
        items.sort(key=lambda i: i["created_at"], reverse=True)
        def checkpoint():
            tmp = index_path.with_suffix(".tmp")
            tmp.write_text(json.dumps(items, ensure_ascii=False, indent=1), encoding="utf-8")
            tmp.replace(index_path)
        checkpoint()  # enrich前に保存（中断しても収集分は残る）
        enrich(items, checkpoint)
        checkpoint()
        write_html(items)
        print(f"scanned {scanned} messages, attachments {attach_seen}, embeds {embed_seen}")
        print(f"done: {added} added, {len(items)} total -> gallery/index.html")
        await client.close()

    await client.start(token)

def _get_json(url, data=None, headers=None):
    import urllib.request
    h = {"User-Agent": "Mozilla/5.0 discord-gallery/0.3"}
    if headers: h.update(headers)
    body = json.dumps(data).encode() if data is not None else None
    if body: h["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=body, headers=h)
    return json.loads(urllib.request.urlopen(req, timeout=30).read())

SNS_RE = re.compile(
    r"https?://(?:x\.com|twitter\.com|www\.pixiv\.net|pixiv\.net|bsky\.app|"
    r"misskey\.io|[\w-]+\.misskey\.[\w.]+|fanbox\.cc|www\.fantia\.jp|fantia\.jp|"
    r"skeb\.jp|booth\.pm|[\w-]+\.booth\.pm)/[^\s<>\"')]+")

def _sns_from_text(text):
    return SNS_RE.findall(text or "")

def enrich(items, checkpoint=None):
    """Danbooru/Pixiv/Misskey/Bluesky/Xからタグと作家SNSを取得（取得済みスキップ）"""
    import time, urllib.parse
    done = 0
    for i in items:
        if "source_urls" not in i:
            i["source_urls"] = re.findall(r"https?://[^\s<>]+", i.get("content") or "")
        if i.get("enriched_v") == 4:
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
                    if uid:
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
                if m and "misskey" in m.group(1):
                    host, note_id = m.group(1), m.group(2)
                    note = _get_json(f"https://{host}/api/notes/show", {"noteId": note_id})
                    for tag in note.get("tags") or []:
                        if tag not in i["tags"]:
                            i["tags"].append(tag)
                    user = note.get("user") or {}
                    if user.get("username"):
                        i["artist_urls"].append(f"https://{host}/@{user['username']}")
                        prof = _get_json(f"https://{host}/api/users/show", {"userId": user["id"]})
                        for f in prof.get("fields") or []:
                            i["artist_urls"] += _sns_from_text(f.get("value") or "")
                        i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    time.sleep(0.5); continue
                m = re.search(r"bsky\.app/profile/([^/]+)/post/([\w]+)", url)
                if m:
                    handle = m.group(1)
                    i["artist_urls"].append(f"https://bsky.app/profile/{handle}")
                    prof = _get_json("https://public.api.bsky.app/xrpc/app.bsky.actor.getProfile"
                                     f"?actor={urllib.parse.quote(handle)}")
                    i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    for tag in re.findall(r"#([^\s#]+)", prof.get("description") or ""):
                        pass
                    time.sleep(0.5); continue
                m = re.search(r"(?:x|twitter)\.com/([^/]+)/status/", url)
                if m and m.group(1) not in ("i", "home", "search"):
                    u = f"https://x.com/{m.group(1)}"
                    if u not in i["artist_urls"]:
                        i["artist_urls"].append(u)
            except Exception as e:
                failed = True
                print(f"  enrich skip {url[:70]}: {e}", flush=True)
        # 発見したSNSプロフィール欄も調べ、別SNSリンクを辿る（1階層）
        for u in list(i["artist_urls"]):
            try:
                m = re.search(r"bsky\.app/profile/([^/]+)", u)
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
                if m and "misskey" in m.group(1):
                    host, username = m.group(1), m.group(2)
                    prof = _get_json(f"https://{host}/api/users/show", {"username": username})
                    for f in prof.get("fields") or []:
                        i["artist_urls"] += _sns_from_text(f.get("value") or "")
                    i["artist_urls"] += _sns_from_text(prof.get("description") or "")
                    continue
            except Exception as e:
                failed = True
                print(f"  profile scan skip {u[:70]}: {e}", flush=True)
        i["artist_urls"] = list(dict.fromkeys(i["artist_urls"]))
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
        from datetime import datetime, timezone, timedelta
        try:
            date = html.escape((datetime.fromisoformat(i["created_at"]) + timedelta(hours=9)).strftime("%Y-%m-%d"))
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
<script>const ITEMS={json.dumps(items, ensure_ascii=False).replace('<', chr(92)+'u003c').replace('>', chr(92)+'u003e').replace('&', chr(92)+'u0026')};</script>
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
    if(/x[.]com|twitter[.]com/.test(u))return 'X';
    if(/misskey|mstdn|mastodon|fedibird/.test(u))return 'Misskey/Fediverse';
    if(/bsky[.]app/.test(u))return 'Bluesky';
    if(/pixiv[.]net/.test(u))return 'Pixiv';
    if(/fanbox[.]cc/.test(u))return 'FANBOX';
    if(/fantia[.]jp/.test(u))return 'Fantia';
    if(/skeb[.]jp/.test(u))return 'Skeb';
    if(/youtube[.]com/.test(u))return 'YouTube';
    if(/nicovideo[.]jp/.test(u))return 'ニコニコ';
    if(/booth[.]pm/.test(u))return 'BOOTH';
    try{{return new URL(u).hostname}}catch(e){{return u}}
  }};
  const sns=[...(i.artist_urls||[])];
  (i.source_urls||[]).forEach(u=>{{
    const m=u.match(/https?:[/][/](?:x|twitter)[.]com[/]([^/]+)/);
    if(m&&!['i','home','search'].includes(m[1]))sns.push('https://x.com/'+m[1]);
  }});
  const snsUniq=[...new Set(sns)].filter(u=>{{try{{return ['http:','https:'].includes(new URL(u).protocol)}}catch(e){{return false}}}});
  document.getElementById('detail-sns').innerHTML=snsUniq.length
    ?snsUniq.map(u=>'<a class="sns-link" href="'+esc(u)+'" target="_blank" rel="noopener">'+esc(snsName(u))+'</a>').join('')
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
    ?src.map(u=>'<a class="src-link" href="'+esc(u)+'" target="_blank" rel="noopener">'+esc(u)+'</a>').join('')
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
