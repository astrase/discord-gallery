//! データ構造と小さなユーティリティ（Python版の gallery/index.json と互換）
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

pub const MEDIA_EXTS: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "mp4", "webm", "mov"];

const RESERVED_NAMES: [&str; 26] = [
    "con", "prn", "aux", "nul", "conin$", "conout$", "com0", "com1", "com2", "com3", "com4",
    "com5", "com6", "com7", "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5",
    "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Item {
    pub message_id: String,
    pub filename: String,
    pub file: String,
    pub channel: String,
    pub author: String,
    pub created_at: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub source_urls: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub artist_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub danbooru_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enriched_v: Option<u32>,
}

impl Item {
    pub fn is_video(&self) -> bool {
        let f = self.file.to_lowercase();
        f.ends_with(".mp4") || f.ends_with(".webm") || f.ends_with(".mov")
    }
}

/// .env を読む（BOM・`export `・引用符に対応）
pub fn load_env(root: &Path) -> HashMap<String, String> {
    let mut env = HashMap::new();
    if let Ok(text) = fs::read_to_string(root.join(".env")) {
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim();
                let bytes = v.as_bytes();
                let v = if bytes.len() >= 2
                    && (bytes[0] == b'"' || bytes[0] == b'\'')
                    && bytes[0] == bytes[bytes.len() - 1]
                {
                    &v[1..v.len() - 1]
                } else {
                    v
                };
                env.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    env
}

/// チャンネル名・スレッド名をフォルダ名に使える形にする
/// （Windows予約名・制御文字・前後のドットと空白も処理する）。
/// 長すぎる名前（日本語100文字のスレッド名はUTF-8で300バイトになりフォルダを
/// 作れない）は、衝突しないよう元の名前のハッシュを付けて100バイト以内に切り詰める。
pub fn safe_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let trimmed = replaced.trim_matches(|c: char| c == '.' || c == ' ');
    let s = if trimmed.is_empty() { "channel" } else { trimmed };
    let stem = s.split('.').next().unwrap_or("").to_lowercase();
    let s = if RESERVED_NAMES.contains(&stem.as_str()) {
        format!("_{s}")
    } else {
        s.to_string()
    };
    if s.len() > 100 {
        let mut end = 91;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        let cut = &s[..end];
        let cut = cut.trim_matches(|c: char| c == '.' || c == ' ');
        let cut = if cut.is_empty() { "channel" } else { cut };
        format!("{cut}-{}", &digest12(name)[..8])
    } else {
        s
    }
}

pub fn digest12(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    format!("{:x}", h.finalize())[..12].to_string()
}

pub fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// JSONを読む。ファイルが無ければ既定値。壊れている場合は空扱いにせずエラーにする
/// （空扱いにすると、次の保存で既存データを上書きしてしまうため）
pub fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            format!(
                "{} が壊れています（{e}）。退避または削除してから再実行してください",
                path.display()
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// 一時ファイルに書いてから置き換える（途中で落ちても壊れたファイルを残さない）
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    if let Err(e) = fs::write(&tmp, data) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dgr-model-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn safe_name_handles_dots_spaces_reserved_names() {
        assert_eq!(safe_name(".."), "channel");
        assert_eq!(safe_name(" . . "), "channel");
        assert_eq!(safe_name("a/b:c"), "a_b_c");
        assert_eq!(safe_name("CON"), "_CON");
        assert_eq!(safe_name("nul.txt"), "_nul.txt");
        assert_eq!(safe_name("ふつう"), "ふつう");
        assert_eq!(safe_name("trailing. "), "trailing");
        assert_eq!(safe_name("conin$"), "_conin$");
        assert_eq!(safe_name("a\u{0}b\nc"), "a_b_c");
    }

    #[test]
    fn safe_name_truncates_long_names_without_colliding() {
        let a = safe_name(&"あ".repeat(100));
        let b = safe_name(&format!("{}い", "あ".repeat(99)));
        assert!(a.len() <= 100, "{}", a.len());
        assert_ne!(a, b);
    }

    #[test]
    fn load_env_handles_bom_quotes_export() {
        let d = tmpdir("env");
        fs::write(
            d.join(".env"),
            "\u{feff}DISCORD_TOKEN=\"abc\"\nexport GUILD_IDS='1,2'\n# c\nCHANNEL_IDS=3\nEMPTY=\n",
        )
        .unwrap();
        let env = load_env(&d);
        assert_eq!(env["DISCORD_TOKEN"], "abc");
        assert_eq!(env["GUILD_IDS"], "1,2");
        assert_eq!(env["CHANNEL_IDS"], "3");
        assert_eq!(env["EMPTY"], "");
    }

    #[test]
    fn corrupt_json_is_an_error_not_an_empty_list() {
        let d = tmpdir("json");
        let p = d.join("index.json");
        fs::write(&p, "{ not json").unwrap();
        let r: Result<Vec<Item>, String> = load_json(&p);
        assert!(r.is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "{ not json"); // 触らない
        let missing: Vec<Item> = load_json(&d.join("nope.json")).unwrap();
        assert!(missing.is_empty());
    }

    #[test]
    fn write_atomic_replaces_and_leaves_no_tmp() {
        let d = tmpdir("atomic");
        let p = d.join("f.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "two");
        assert!(!d.join("f.json.tmp").exists());
    }

    #[test]
    fn python_index_json_round_trips_without_losing_fields() {
        let src = r#"[{"message_id":"1","filename":"a.png","file":"media/c/a.png","channel":"c","author":"u","created_at":"2026-12-26T00:00:00+00:00","content":"x","source_urls":["https://x.com/a/status/1"],"tags":["t"],"artist":"a","artist_urls":["https://x.com/a"],"danbooru_id":5,"enriched_v":4}]"#;
        let items: Vec<Item> = serde_json::from_str(src).unwrap();
        let back: serde_json::Value = serde_json::to_value(&items).unwrap();
        let orig: serde_json::Value = serde_json::from_str(src).unwrap();
        assert_eq!(back, orig);
    }
}
