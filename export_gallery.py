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
    safe = re.sub(r'[\\/:*?"<>|]', "_", channel.name).strip() or "channel"
    return safe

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

    @client.event
    async def on_ready():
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
            for ch in guild.text_channels:
                if ch.permissions_for(guild.me).read_message_history:
                    channels.append(ch)
                    channels.extend(ch.threads)
            print(f"{guild.name}: {len(channels)} channels")
        for cid in channel_ids:
            channel = client.get_channel(cid)
            if channel is None:
                print(f"channel {cid} not found (botが参加してるサーバーか確認)")
                continue
            channels.append(channel)
        print(f"channels: {len(channels)}", flush=True)
        for channel in channels:
            print(f"scanning #{channel.name} ...", flush=True)
            async for msg in channel.history(limit=None, oldest_first=True):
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
                    if not dest.exists():
                        req = urllib.request.Request(att.url, headers={"User-Agent": "Mozilla/5.0"})
                        dest.write_bytes(urllib.request.urlopen(req, timeout=60).read())
                    items.append({
                        "message_id": str(msg.id), "filename": att.filename,
                        "file": f"media/{cdir}/{name}", "channel": channel.name,
                        "author": str(msg.author), "created_at": msg.created_at.isoformat(),
                        "content": msg.content[:200],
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
                            req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
                            dest.write_bytes(urllib.request.urlopen(req, timeout=60).read())
                    except Exception as e:
                        print(f"  skip {clean[:80]}: {e}", flush=True)
                        continue
                    items.append({
                        "message_id": str(msg.id), "filename": pathlib.Path(clean).name,
                        "file": f"media/{cdir}/{name}", "channel": channel.name,
                        "author": str(msg.author), "created_at": msg.created_at.isoformat(),
                        "content": (msg.content or "")[:200],
                    })
                    seen.add(key); added += 1
        items.sort(key=lambda i: i["created_at"], reverse=True)
        index_path.write_text(json.dumps(items, ensure_ascii=False, indent=1), encoding="utf-8")
        write_html(items)
        print(f"scanned {scanned} messages, attachments {attach_seen}, embeds {embed_seen}")
        print(f"done: {added} added, {len(items)} total -> gallery/index.html")
        await client.close()

    await client.start(token)

def write_html(items):
    cards = []
    for i in items:
        f = html.escape(i["file"]); cap = html.escape(i["content"] or i["filename"])
        date = html.escape(i["created_at"][:10]); ch = html.escape(i["channel"])
        if f.endswith((".mp4", ".webm", ".mov")):
            media = f'<video src="{f}" controls preload="metadata"></video>'
        else:
            media = f'<a href="{f}" target="_blank"><img src="{f}" loading="lazy" alt="{cap}"></a>'
        cards.append(f'<figure>{media}<figcaption>{cap}<br><small>{date} · #{ch}</small></figcaption></figure>')
    page = f"""<!DOCTYPE html><html lang="ja"><head><meta charset="utf-8">
<title>Discord Gallery</title><style>
body{{background:#1b1e26;color:#e6e9f0;font-family:sans-serif;margin:24px}}
.grid{{columns:4 260px;column-gap:16px}}figure{{break-inside:avoid;margin:0 0 16px;background:#20242f;border-radius:10px;padding:10px}}
img,video{{width:100%;border-radius:6px;display:block}}figcaption{{font-size:13px;margin-top:8px;word-break:break-all}}
small{{color:#9aa4b5}}</style></head><body>
<h1>Discord Gallery ({len(items)})</h1><div class="grid">{''.join(cards)}</div></body></html>"""
    (OUT / "index.html").write_text(page, encoding="utf-8")

if __name__ == "__main__":
    asyncio.run(main())
