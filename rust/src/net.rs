//! 外部URLのダウンロード（SSRF対策・サイズ上限・部分ファイルを残さない）
use std::error::Error as StdError;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAX_BYTES: u64 = 200 * 1024 * 1024;
/// 1ファイルのダウンロード全体の上限。少しずつ流し続ける相手で止まらないようにする
const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(600);

/// ダウンロードの失敗。`Permanent` はやり直しても成功しない失敗（404・サイズ超過・内部アドレス宛など）、
/// `Transient` はやり直す価値のある失敗（タイムアウト・5xx・切断など）。
#[derive(Debug)]
pub enum DlError {
    Permanent(String),
    Transient(String),
}

impl std::fmt::Display for DlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DlError::Permanent(s) | DlError::Transient(s) => f.write_str(s),
        }
    }
}

/// 検査の例外。本番では常に空。テストでだけ、ローカルのサーバー（"127.0.0.1:ポート"）を許可する。
#[derive(Clone, Default)]
pub struct Guard {
    allow: Arc<Vec<String>>,
}

impl Guard {
    #[cfg(test)]
    pub fn allowing(hosts: &[&str]) -> Self {
        Guard { allow: Arc::new(hosts.iter().map(|s| s.to_string()).collect()) }
    }

    fn allows(&self, url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else { return false };
        let key = format!("{}:{}", host, url.port_or_known_default().unwrap_or(0));
        self.allow.iter().any(|a| *a == key)
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0 // 0.0.0.0/8
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT（Tailscale など）
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 192.88.99.0/24（6to4リレー、廃止）
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15
        || o[0] >= 240) // 240.0.0.0/4 予約
}

/// 公開アドレスか（loopback・LAN・リンクローカル・CGNAT・ULA・予約・埋め込みIPv4なども弾く）
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
            };
            if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
                return is_public_v4(embedded(s[6], s[7])); // NAT64（64:ff9b::/96）
            }
            if s[0] == 0x2002 {
                return is_public_v4(embedded(s[1], s[2])); // 6to4
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || s[..6] == [0, 0, 0, 0, 0, 0] // ::/96（IPv4互換）
                || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1) // 64:ff9b:1::/48 ローカル用NAT64（埋め込み位置が一定でない）
                || (s[0] == 0x0100 && s[1..4] == [0, 0, 0]) // 100::/64 破棄用
                || (s[0] == 0x2001 && s[1] == 0) // 2001::/32 Teredo（埋め込み先が内部でも通ってしまう）
                || (s[0] == 0x2001 && s[1] == 0x0002) // 2001:2::/48 ベンチマーク用
                || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0020) // 2001:20::/28 ORCHIDv2
                || (s[0] == 0x3fff && s[1] < 0x1000) // 3fff::/20 ドキュメント用
                || s[0] == 0x5f00 // 5f00::/16 SRv6
                || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
                || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 リンクローカル
                || (s[0] & 0xffc0) == 0xfec0 // fec0::/10 サイトローカル（廃止）
                || (s[0] == 0x2001 && s[1] == 0x0db8)) // ドキュメント用
        }
    }
}

/// URLそのものの検査（スキーム・IPリテラル・明らかな内部名）。
/// DNS名が内部アドレスに解決されるケースは、接続時にリゾルバ側で弾く。
pub fn check_url(url: &reqwest::Url, guard: &Guard) -> Result<(), String> {
    if guard.allows(url) {
        return Ok(());
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("scheme blocked: {}", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("url credentials blocked".to_string());
    }
    // 標準ポート以外は、公開IPの裏にある別サービスへの盲目的なGET（SSRF）になりうるので弾く。
    // Url::port() は標準ポートのとき None を返すので、Some はすべて非標準ポート
    if let Some(port) = url.port() {
        return Err(format!("non-standard port blocked: {port}"));
    }
    let host = url.host_str().ok_or_else(|| "empty host".to_string())?;
    // URLパーサーが 127.1・10進・16進表記を 127.0.0.1 に正規化済みの値が入る。IPv6は [ ] で囲まれる
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(format!("non-public address blocked: {host}"));
        }
        return Ok(());
    }
    // 末尾のドット（"localhost."）や大文字小文字の違いで抜けられないようにする
    let lower = host.to_lowercase();
    let lower = lower.trim_end_matches('.');
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
        return Err(format!("non-public address blocked: {host}"));
    }
    Ok(())
}

/// 解決結果のうち公開アドレスだけを残す。1つも残らなければエラー。
pub fn filter_public(host: &str, addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, String> {
    if addrs.is_empty() {
        return Err(format!("no address for {host}"));
    }
    let public: Vec<SocketAddr> = addrs.iter().copied().filter(|a| is_public_ip(a.ip())).collect();
    if public.is_empty() {
        return Err(format!("non-public address blocked: {host} -> {}", addrs[0].ip()));
    }
    Ok(public)
}

/// 接続の直前（名前解決の結果）で公開アドレスかを検査するリゾルバ。
/// 検査と接続の間に再解決される隙間（DNSリバインディング）がない。
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let lookup = host.clone();
            let addrs = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                (lookup.as_str(), 0u16).to_socket_addrs().map(|i| i.collect::<Vec<_>>())
            })
            .await
            .map_err(|e| Box::new(e) as Box<dyn StdError + Send + Sync>)?
            .map_err(|e| Box::new(e) as Box<dyn StdError + Send + Sync>)?;
            let public = filter_public(&host, addrs)
                .map_err(|e| Box::<dyn StdError + Send + Sync>::from(e))?;
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// ダウンロード用クライアント。リダイレクトは毎回検査し、名前解決は公開アドレスだけに限る。
pub fn build_client(guard: &Guard) -> reqwest::blocking::Client {
    let g = guard.clone();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        match check_url(attempt.url(), &g) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(e),
        }
    });
    reqwest::blocking::Client::builder()
        .user_agent("discord-gallery-rust/0.2")
        .connect_timeout(Duration::from_secs(15))
        // 無通信のまま止まらないための全体の上限（ダウンロード側の期限より少し長く）
        .timeout(DOWNLOAD_DEADLINE + Duration::from_secs(60))
        // 環境変数のプロキシ経由だとプロキシ側で名前解決され、公開アドレス検査を素通りできる
        .no_proxy()
        .redirect(policy)
        .dns_resolver(Arc::new(PublicOnlyResolver))
        .build()
        .expect("client")
}

/// リクエスト失敗を、やり直す価値があるかで分類する（エラーの原因チェーンも見る）
fn classify_send_error(e: &reqwest::Error) -> DlError {
    let mut msg = e.to_string();
    let mut src = StdError::source(e);
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    if msg.contains("non-public address blocked")
        || msg.contains("scheme blocked")
        || msg.contains("too many redirects")
        || msg.contains("empty host")
        || msg.contains("url credentials blocked")
        || msg.contains("non-standard port blocked")
    {
        DlError::Permanent(msg)
    } else {
        DlError::Transient(msg)
    }
}

pub fn download(
    client: &reqwest::blocking::Client,
    guard: &Guard,
    url: &str,
    dest: &Path,
) -> Result<(), DlError> {
    download_with_limit(client, guard, url, dest, MAX_BYTES)
}

/// 先頭バイトが既知の画像/動画形式か。
/// 拡張子だけ .png で中身がHTMLのファイルを保存すると、ギャラリーをHTTP配信したときに
/// ブラウザのコンテンツスニッフィングでHTMLとして実行される恐れがあるため、
/// 実体がメディアでないものは保存しない（拡張子と形式の不一致は許す）。
fn looks_like_media(head: &[u8]) -> bool {
    head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(b"\xff\xd8\xff")
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || (head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP")
        // mp4 / mov（ftyp で始まらない古い QuickTime 等も、先頭ボックスの種類で許す）
        || (head.len() >= 8
            && matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot"))
        || head.starts_with(b"\x1a\x45\xdf\xa3") // webm (EBML)
}

/// 安全なダウンロード。
/// - 接続前にURLを検査し、リダイレクト・名前解決は `build_client` 側で検査する
/// - `.part` に書き、完了してから `dest` に置き換える（途中で切れたファイルを残さない）
/// - サイズ上限はストリーミング中に強制する（Content-Length が無くても超えたら止める）
/// - 全体の期限を超えたら打ち切る（少しずつ流し続ける相手で止まらない）
/// - dest がメディア拡張子なら、中身が画像/動画でないものは保存しない
pub fn download_with_limit(
    client: &reqwest::blocking::Client,
    guard: &Guard,
    url: &str,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), DlError> {
    download_inner(client, guard, url, dest, max_bytes, DOWNLOAD_DEADLINE)
}

fn download_inner(
    client: &reqwest::blocking::Client,
    guard: &Guard,
    url: &str,
    dest: &Path,
    max_bytes: u64,
    deadline: Duration,
) -> Result<(), DlError> {
    let parsed = reqwest::Url::parse(url).map_err(|e| DlError::Permanent(e.to_string()))?;
    check_url(&parsed, guard).map_err(DlError::Permanent)?;
    let mut part_name = dest.as_os_str().to_owned();
    part_name.push(".part");
    let part = std::path::PathBuf::from(part_name);

    let result = (|| -> Result<(), DlError> {
        let resp = client.get(parsed).send().map_err(|e| classify_send_error(&e))?;
        let status = resp.status();
        if !status.is_success() {
            let msg = format!("HTTP {status}");
            return Err(if status.is_client_error() && status.as_u16() != 408 && status.as_u16() != 429 {
                DlError::Permanent(msg)
            } else {
                DlError::Transient(msg)
            });
        }
        let expected = resp.content_length();
        if matches!(expected, Some(len) if len > max_bytes) {
            return Err(DlError::Permanent("file too large".into()));
        }
        let mut file = fs::File::create(&part).map_err(|e| DlError::Transient(e.to_string()))?;
        let started = Instant::now();
        let mut limited = resp.take(max_bytes + 1);
        let mut written: u64 = 0;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = limited.read(&mut buf).map_err(|e| DlError::Transient(e.to_string()))?;
            if n == 0 {
                break;
            }
            if started.elapsed() > deadline {
                return Err(DlError::Transient("download deadline exceeded".into()));
            }
            written += n as u64;
            if written > max_bytes {
                return Err(DlError::Permanent("file too large".into()));
            }
            io::Write::write_all(&mut file, &buf[..n])
                .map_err(|e| DlError::Transient(e.to_string()))?;
        }
        if let Some(len) = expected {
            if written != len {
                return Err(DlError::Transient(format!("incomplete download ({written}/{len} bytes)")));
            }
        }
        drop(file);
        let ext = dest.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if crate::model::MEDIA_EXTS.contains(&ext.as_str()) {
            let mut head = [0u8; 16];
            let n = fs::File::open(&part)
                .and_then(|mut f| f.read(&mut head))
                .map_err(|e| DlError::Transient(e.to_string()))?;
            if !looks_like_media(&head[..n]) {
                return Err(DlError::Permanent("not a media file".into()));
            }
        }
        fs::rename(&part, dest).map_err(|e| DlError::Transient(e.to_string()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    fn url(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).unwrap()
    }

    #[test]
    fn non_public_destinations_are_blocked() {
        let g = Guard::default();
        for u in [
            "http://127.0.0.1/a.png", "http://127.1/a.png", "http://2130706433/a.png",
            "http://0x7f000001/a.png", "http://0.0.0.0/a.png", "http://localhost/a.png",
            "http://foo.localhost/a.png", "http://localhost./a.png", "http://printer.local./a.png",
            "http://printer.local/a.png", "http://[::1]/a.png",
            "http://[::ffff:127.0.0.1]/a.png", "http://[::ffff:192.168.1.5]/a.png",
            "http://[fd00::1]/a.png", "http://[fe80::1]/a.png", "http://[64:ff9b::7f00:1]/a.png",
            "http://[2002:7f00:1::1]/a.png", "http://10.0.0.5/a.png", "http://172.16.0.1/a.png",
            "http://192.168.1.1/a.png", "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/a.png", "http://100.127.255.254/a.png", "http://198.18.0.1/a.png",
            "http://224.0.0.1/a.png", "http://255.255.255.255/a.png", "http://240.0.0.1/a.png",
            "http://[64:ff9b:1::7f00:1]/a.png", "http://[2001:0:7f00:1::1]/a.png",
            "http://[100::1]/a.png", "http://[2001:2::1]/a.png", "http://[2001:20::1]/a.png",
            "http://[3fff::1]/a.png", "http://[5f00::1]/a.png", "http://192.88.99.1/a.png",
            "http://93.184.216.34:2375/a.png", "https://93.184.216.34:8443/a.png",
            "http://user:pass@93.184.216.34/a.png",
        ] {
            assert!(check_url(&url(u), &g).is_err(), "should be blocked: {u}");
        }
    }

    #[test]
    fn other_schemes_are_blocked() {
        let g = Guard::default();
        for u in ["file:///etc/passwd", "ftp://example.com/a.png", "data:text/plain,hi"] {
            assert!(check_url(&url(u), &g).is_err(), "should be blocked: {u}");
        }
    }

    #[test]
    fn public_addresses_are_allowed() {
        let g = Guard::default();
        for u in [
            "https://93.184.216.34/a.png", "https://cdn.discordapp.com/a.png",
            "http://[2606:2800:220:1:248:1893:25c8:1946]/a.png", "http://100.63.255.255/a.png",
            "http://[64:ff9b::5db8:d822]/a.png",
        ] {
            assert!(check_url(&url(u), &g).is_ok(), "should be allowed: {u}");
        }
    }

    #[test]
    fn resolver_keeps_only_public_addresses() {
        let a = |s: &str| -> SocketAddr { s.parse().unwrap() };
        // すべて内部 → エラー
        assert!(filter_public("evil.example", vec![a("127.0.0.1:0"), a("192.168.0.9:0")]).is_err());
        // 公開と内部が混在 → 公開だけ残す（内部へは接続しない）
        let kept = filter_public("mixed.example", vec![a("10.0.0.1:0"), a("93.184.216.34:0")]).unwrap();
        assert_eq!(kept, vec![a("93.184.216.34:0")]);
        assert!(filter_public("none.example", vec![]).is_err());
    }

    // ---- 実際のHTTP（ローカルのサーバー）----

    fn serve<F>(handler: F) -> u16
    where
        F: Fn(&str, &mut TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let h = handler.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    h(&path, &mut s);
                });
            }
        });
        port
    }

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dgr-net-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ok(s: &mut TcpStream, body: &[u8]) {
        let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = s.write_all(body);
    }

    fn files(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        v.sort();
        v
    }

    fn local_guard(port: u16) -> Guard {
        Guard::allowing(&[&format!("127.0.0.1:{port}")])
    }

    #[test]
    fn download_success_replaces_part_file() {
        let port = serve(|_, s| ok(s, b"\x89PNG\r\n\x1a\nDATA"));
        let g = local_guard(port);
        let d = tmpdir("ok");
        download(&build_client(&g), &g, &format!("http://127.0.0.1:{port}/a.png"), &d.join("f.png")).unwrap();
        assert_eq!(fs::read(d.join("f.png")).unwrap(), b"\x89PNG\r\n\x1a\nDATA");
        assert_eq!(files(&d), vec!["f.png"]);
    }

    #[test]
    fn mp4_mov_without_ftyp_head_box_is_media() {
        // ftyp で始まらない古い QuickTime 等（wide/moov/mdat/free/skip/pnot 先頭）も保存できる
        for bx in [b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot"] {
            let mut head = b"\x00\x00\x00\x18".to_vec();
            head.extend_from_slice(bx);
            head.extend_from_slice(b"DATA");
            assert!(looks_like_media(&head), "{bx:?}");
        }
        assert!(!looks_like_media(b"<html><script>alert(1)</script>"));
    }

    #[test]
    fn html_disguised_as_png_is_not_saved() {
        let port = serve(|_, s| ok(s, b"<html><script>alert(1)</script></html>"));
        let g = local_guard(port);
        let d = tmpdir("html");
        let r = download(&build_client(&g), &g, &format!("http://127.0.0.1:{port}/a.png"), &d.join("f.png"));
        assert!(matches!(r, Err(DlError::Permanent(_))), "{r:?}");
        assert!(files(&d).is_empty(), "{:?}", files(&d));
    }

    #[test]
    fn slow_drip_hits_the_deadline() {
        let port = serve(|_, s| {
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n");
            let _ = s.write_all(b"x");
            let _ = s.flush();
            std::thread::sleep(Duration::from_millis(400));
            let _ = s.write_all(&vec![b'y'; 99]);
        });
        let g = local_guard(port);
        let d = tmpdir("drip");
        let r = download_inner(
            &build_client(&g), &g, &format!("http://127.0.0.1:{port}/a.bin"), &d.join("f.bin"),
            MAX_BYTES, Duration::from_millis(100),
        );
        assert!(matches!(r, Err(DlError::Transient(_))), "{r:?}");
        assert!(files(&d).is_empty(), "{:?}", files(&d));
    }

    #[test]
    fn truncated_download_fails_and_leaves_nothing() {
        let port = serve(|_, s| {
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n");
            let _ = s.write_all(&vec![b'x'; 1000]);
            let _ = s.flush();
        });
        let g = local_guard(port);
        let d = tmpdir("trunc");
        let r = download(&build_client(&g), &g, &format!("http://127.0.0.1:{port}/a.png"), &d.join("f.png"));
        assert!(matches!(r, Err(DlError::Transient(_))), "{r:?}");
        assert!(files(&d).is_empty(), "{:?}", files(&d));
    }

    #[test]
    fn over_limit_is_permanent_both_with_and_without_content_length() {
        let port = serve(|path, s| {
            if path == "/len" {
                ok(s, &vec![b'x'; 5000]);
            } else {
                // Content-Length なしで流し続ける
                let _ = write!(s, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                for _ in 0..50 {
                    if s.write_all(&vec![b'y'; 1000]).is_err() {
                        return;
                    }
                }
            }
        });
        let g = local_guard(port);
        let c = build_client(&g);
        for path in ["/len", "/stream"] {
            let d = tmpdir("big");
            let r = download_with_limit(&c, &g, &format!("http://127.0.0.1:{port}{path}"), &d.join("f.bin"), 2000);
            assert!(matches!(r, Err(DlError::Permanent(_))), "{path}: {r:?}");
            assert!(files(&d).is_empty(), "{path}: {:?}", files(&d));
        }
    }

    #[test]
    fn http_status_classification() {
        let port = serve(|path, s| {
            let code = match path {
                "/404" => "404 Not Found",
                "/429" => "429 Too Many Requests",
                _ => "503 Service Unavailable",
            };
            let _ = write!(s, "HTTP/1.1 {code}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let g = local_guard(port);
        let c = build_client(&g);
        let d = tmpdir("status");
        let get = |p: &str| download(&c, &g, &format!("http://127.0.0.1:{port}{p}"), &d.join("f"));
        assert!(matches!(get("/404"), Err(DlError::Permanent(_))));
        assert!(matches!(get("/429"), Err(DlError::Transient(_))));
        assert!(matches!(get("/503"), Err(DlError::Transient(_))));
    }

    #[test]
    fn redirect_to_a_non_public_host_is_refused() {
        let secret = serve(|_, s| ok(s, b"SECRET"));
        let front = serve(move |_, s| {
            let _ = write!(
                s,
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{secret}/secret.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        });
        // front だけを許可する。リダイレクト先（secret）は許可しない
        let g = local_guard(front);
        let d = tmpdir("redir");
        let r = download(&build_client(&g), &g, &format!("http://127.0.0.1:{front}/start.png"), &d.join("f.png"));
        assert!(matches!(r, Err(DlError::Permanent(_))), "{r:?}");
        assert!(files(&d).is_empty());
    }

    #[test]
    fn dns_name_resolving_to_loopback_is_refused() {
        // 実運用と同じクライアント（許可リストなし）。localhost は名前解決の結果 127.0.0.1 になる
        let g = Guard::default();
        let d = tmpdir("dns");
        for name in ["localhost", "LOCALHOST.", "foo.localhost"] {
            let r = download(&build_client(&g), &g, &format!("http://{name}:9/a.png"), &d.join("f.png"));
            assert!(matches!(r, Err(DlError::Permanent(_))), "{name}: {r:?}");
        }
    }

    #[test]
    fn literal_loopback_is_refused_before_connecting() {
        let g = Guard::default();
        let d = tmpdir("lit");
        for u in ["http://127.0.0.1:9/a.png", "http://0.0.0.0:9/a.png", "http://[::1]:9/a.png"] {
            let r = download(&build_client(&g), &g, u, &d.join("f.png"));
            assert!(matches!(r, Err(DlError::Permanent(_))), "{u}: {r:?}");
        }
    }
}
