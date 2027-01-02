//! Discord REST API（Gatewayは使わない）とチャンネルの列挙
//!
//! 注意: REST でも Message Content Intent（特権インテント）が必要。
//! Developer Portal でオンにしていないと、他人の投稿の content / embeds / attachments が空で返る。
use serde_json::Value;
use std::collections::HashSet;
use std::io::Read;
use std::time::Duration;

pub const API_BASE: &str = "https://discord.com/api/v10";
/// API応答の上限（メッセージ100件分でも十分収まる大きさ）
const MAX_API_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug)]
pub enum ApiError {
    Http(u16),
    Other(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Http(c) => write!(f, "HTTP {c}"),
            ApiError::Other(s) => f.write_str(s),
        }
    }
}

/// テストで差し替えられるようにAPI呼び出しを抽象化する
pub trait Api {
    fn get(&self, path: &str) -> Result<Value, ApiError>;
}

pub struct Discord {
    client: reqwest::blocking::Client,
    token: String,
}

impl Discord {
    pub fn new(token: String) -> Self {
        let client = reqwest::blocking::Client::builder()
            .user_agent("discord-gallery-rust/0.2")
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            // APIはリダイレクトしない。追跡するとトークン付きリクエストの宛先や
            // 応答の出所が discord.com 以外になりうるので、3xx はエラーとして扱う
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        Discord { client, token }
    }
}

/// Retry-After の待ち時間。異常な値（負数・無限大・巨大な秒数）で
/// panic したり際限なく待ったりしないよう 0〜60秒に収める。
fn retry_wait(header: Option<&str>) -> Duration {
    let secs = header.and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0);
    let secs = if secs.is_finite() { secs.clamp(0.0, 60.0) } else { 1.0 };
    Duration::from_secs_f64(secs + 0.1)
}

impl Api for Discord {
    fn get(&self, path: &str) -> Result<Value, ApiError> {
        let mut rate_limited = 0u32;
        let mut server_errors = 0u64;
        loop {
            let resp = self
                .client
                .get(format!("{API_BASE}{path}"))
                .header("Authorization", format!("Bot {}", self.token))
                .send()
                .map_err(|e| ApiError::Other(e.to_string()))?;
            let status = resp.status().as_u16();
            if status == 429 {
                rate_limited += 1;
                if rate_limited > 20 {
                    return Err(ApiError::Http(429));
                }
                let wait = retry_wait(
                    resp.headers().get("retry-after").and_then(|v| v.to_str().ok()),
                );
                std::thread::sleep(wait);
                continue;
            }
            if status >= 500 && server_errors < 3 {
                server_errors += 1;
                std::thread::sleep(Duration::from_secs(2 * server_errors));
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(ApiError::Http(status));
            }
            // 応答を際限なくメモリへ読み込まない
            let mut raw = Vec::new();
            resp.take(MAX_API_BYTES + 1)
                .read_to_end(&mut raw)
                .map_err(|e| ApiError::Other(e.to_string()))?;
            if raw.len() as u64 > MAX_API_BYTES {
                return Err(ApiError::Other("api response too large".into()));
            }
            return serde_json::from_slice(&raw).map_err(|e| ApiError::Other(e.to_string()));
        }
    }
}

/// 走査対象のチャンネル（スレッドを含む）
#[derive(Clone, Debug, PartialEq)]
pub struct Chan {
    pub id: String,
    pub name: String,
    /// CHANNEL_IDS で明示されたもの。権限が無いときはエラーにする（GUILD_IDS 由来は静かに飛ばす）
    pub explicit: bool,
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// DiscordのID（snowflake）らしい文字列か。API応答由来のIDをそのままURLパスへ
/// 埋め込むため、数字以外が混ざったものは使わない（パス改変の防止）。
pub fn is_snowflake(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

/// クエリ値をパーセントエンコードする（& や = で別パラメータを差し込めないように）
fn encode_query(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'~' | b'-' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// アーカイブ済みの公開スレッド（フォーラムの投稿を含む）を集める。
/// 権限が無いチャンネルでは失敗するのが普通なので、エラーは静かに無視する。
fn archived_threads(api: &dyn Api, parent_id: &str) -> Vec<Chan> {
    let mut out = Vec::new();
    let mut before: Option<String> = None;
    for _ in 0..200 {
        let mut path = format!("/channels/{parent_id}/threads/archived/public?limit=100");
        if let Some(b) = &before {
            path.push_str(&format!("&before={}", encode_query(b)));
        }
        let Ok(v) = api.get(&path) else { break };
        let threads = v["threads"].as_array().cloned().unwrap_or_default();
        for t in &threads {
            let id = s(&t["id"]);
            if is_snowflake(&id) {
                out.push(Chan { id, name: s(&t["name"]), explicit: false });
            }
        }
        let last = threads.last().and_then(|t| t["thread_metadata"]["archive_timestamp"].as_str());
        match (v["has_more"].as_bool().unwrap_or(false), last) {
            (true, Some(ts)) => before = Some(ts.to_string()),
            _ => break,
        }
    }
    out
}

/// 走査するチャンネルを集める。戻り値の bool は「列挙中にエラーがあったか」。
///
/// - テキスト(0)とアナウンス(5)は本体を走査する
/// - フォーラム(15)・メディア(16)は投稿＝スレッドが本体なので、本体は走査せずスレッドだけ集める
/// - スレッドはアクティブ分とアーカイブ済み(公開)分を集める
pub fn discover_channels(
    api: &dyn Api,
    guild_ids: &[String],
    channel_ids: &[String],
) -> (Vec<Chan>, bool) {
    let mut chans: Vec<Chan> = Vec::new();
    let mut had_error = false;
    for gid in guild_ids {
        if !is_snowflake(gid) {
            had_error = true;
            continue;
        }
        let list = match api.get(&format!("/guilds/{gid}/channels")) {
            Ok(Value::Array(list)) => list,
            Ok(_) => continue,
            Err(e) => {
                eprintln!("guild {gid}: {e}");
                had_error = true;
                continue;
            }
        };
        for ch in &list {
            let ty = ch["type"].as_u64().unwrap_or(99);
            let id = s(&ch["id"]);
            if !is_snowflake(&id) {
                continue;
            }
            if matches!(ty, 0 | 5) {
                chans.push(Chan { id: id.clone(), name: s(&ch["name"]), explicit: false });
            }
            if matches!(ty, 0 | 5 | 15 | 16) {
                chans.extend(archived_threads(api, &id));
            }
        }
        match api.get(&format!("/guilds/{gid}/threads/active")) {
            Ok(v) => {
                for t in v["threads"].as_array().into_iter().flatten() {
                    let id = s(&t["id"]);
                    if is_snowflake(&id) {
                        chans.push(Chan { id, name: s(&t["name"]), explicit: false });
                    }
                }
            }
            Err(e) => {
                eprintln!("guild {gid} のアクティブスレッドを取得できません: {e}");
                had_error = true;
            }
        }
    }
    for cid in channel_ids {
        if !is_snowflake(cid) {
            had_error = true;
            continue;
        }
        match api.get(&format!("/channels/{cid}")) {
            Ok(ch) => {
                let ty = ch["type"].as_u64().unwrap_or(0);
                if matches!(ty, 15 | 16) {
                    eprintln!("channel {cid}: フォーラム/メディアチャンネルは GUILD_IDS で指定してください（投稿はスレッドとして取得します）");
                    had_error = true;
                    continue;
                }
                let name = ch["name"].as_str().unwrap_or("channel").to_string();
                chans.push(Chan { id: cid.clone(), name, explicit: true });
            }
            Err(e) => {
                eprintln!("channel {cid}: {e}");
                had_error = true;
            }
        }
    }
    // 重複を除く（GUILD_IDS と CHANNEL_IDS の両方に出たものは、明示扱いを優先）
    let mut seen: HashSet<String> = HashSet::new();
    let explicit_ids: HashSet<String> =
        chans.iter().filter(|c| c.explicit).map(|c| c.id.clone()).collect();
    let mut out = Vec::new();
    for mut c in chans {
        if c.id.is_empty() || !seen.insert(c.id.clone()) {
            continue;
        }
        if explicit_ids.contains(&c.id) {
            c.explicit = true;
        }
        out.push(c);
    }
    (out, had_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_wait_is_clamped() {
        assert_eq!(retry_wait(Some("2")), Duration::from_secs_f64(2.1));
        assert_eq!(retry_wait(Some("99999")), Duration::from_secs_f64(60.1));
        assert_eq!(retry_wait(Some("-5")), Duration::from_secs_f64(0.1));
        assert_eq!(retry_wait(Some("inf")), Duration::from_secs_f64(1.1));
        assert_eq!(retry_wait(Some("abc")), Duration::from_secs_f64(1.1));
        assert_eq!(retry_wait(None), Duration::from_secs_f64(1.1));
    }

    #[test]
    fn snowflake_and_query_encoding() {
        assert!(is_snowflake("123456789012345678"));
        assert!(!is_snowflake(""));
        assert!(!is_snowflake("../../users/@me"));
        assert!(!is_snowflake("123&limit=1"));
        assert_eq!(encode_query("2026-01-01T00:00:00+00:00"), "2026-01-01T00:00:00%2B00:00");
        assert_eq!(encode_query("x&limit=1#y"), "x%26limit%3D1%23y");
    }
}
