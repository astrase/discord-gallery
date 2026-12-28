//! Discord REST API（Gatewayは使わない）とチャンネルの列挙
//!
//! 注意: REST でも Message Content Intent（特権インテント）が必要。
//! Developer Portal でオンにしていないと、他人の投稿の content / embeds / attachments が空で返る。
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

pub const API_BASE: &str = "https://discord.com/api/v10";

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
            .build()
            .expect("client");
        Discord { client, token }
    }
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
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(1.0);
                std::thread::sleep(Duration::from_secs_f64(wait + 0.1));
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
            return resp.json().map_err(|e| ApiError::Other(e.to_string()));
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

/// アーカイブ済みの公開スレッド（フォーラムの投稿を含む）を集める。
/// 権限が無いチャンネルでは失敗するのが普通なので、エラーは静かに無視する。
fn archived_threads(api: &dyn Api, parent_id: &str) -> Vec<Chan> {
    let mut out = Vec::new();
    let mut before: Option<String> = None;
    for _ in 0..200 {
        let mut path = format!("/channels/{parent_id}/threads/archived/public?limit=100");
        if let Some(b) = &before {
            path.push_str(&format!("&before={}", b.replace('+', "%2B")));
        }
        let Ok(v) = api.get(&path) else { break };
        let threads = v["threads"].as_array().cloned().unwrap_or_default();
        for t in &threads {
            out.push(Chan { id: s(&t["id"]), name: s(&t["name"]), explicit: false });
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
                    chans.push(Chan { id: s(&t["id"]), name: s(&t["name"]), explicit: false });
                }
            }
            Err(e) => {
                eprintln!("guild {gid} のアクティブスレッドを取得できません: {e}");
                had_error = true;
            }
        }
    }
    for cid in channel_ids {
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
