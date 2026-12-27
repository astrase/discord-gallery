# Discordプライベートギャラリー

自分のDiscordサーバーに保存したメディアを、自分だけ見れるWebギャラリーにするキット。

## 手順
1. 既存Botのトークンと、対象チャンネルIDを `.env` に書く
   ```
   DISCORD_TOKEN=（Botトークン。誰にも見せない）
   GUILD_IDS=123456789（サーバー単位。全テキストチャンネルが対象）
   # CHANNEL_IDS=987654321（チャンネル単位で絞る場合）
   ```
   サーバーID／チャンネルIDはDiscordの開発者モードONで右クリック→「IDをコピー」。Botが読めるチャンネルだけが対象になる
2. `pip install discord.py`（既存Bot環境なら不要）
3. `python export_gallery.py`
4. `gallery/index.html` をブラウザで開く

## 自分だけ見る方法
- ローカルで開くだけなら外部公開なし
- スマホから見るなら、PCで `cd gallery && python -m http.server 8000 --bind （PCのTailscale IP）` を起動して、
  Tailscale経由で `http://（PCのTailscale IP）:8000` を開く（--bindなしだとLAN全体に公開される）
- 公開ホスティングには置かない（トークンもメディアも外に出さない）

## 仕様
- 画像・動画の添付をダウンロードして `gallery/media/` に保存（署名URL切れ対策）
- 2回目以降は差分だけ取得
- 日付の新しい順、チャンネル名と投稿文キャプション付き
