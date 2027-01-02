//! Discordサーバーの保存メディアをローカルギャラリー化する（Rust版）
//!
//! Python版 export_gallery.py と同じ gallery/index.json 形式を読み書きする。
//! Gatewayは使わずREST APIのみ。ただし REST でも Message Content Intent（特権インテント）が
//! 必要で、Developer Portal でオンにしていないと投稿の本文・添付が空で返る。
mod discord;
mod model;
mod net;
mod render;
mod scan;

use discord::{discover_channels, Api, ApiError, Discord};
use model::{load_env, load_json, write_atomic, Item};
use scan::{seen_from_items, Fetch, HttpFetch, Scanner, Stats};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Config {
    pub root: PathBuf,
    pub guild_ids: Vec<String>,
    pub channel_ids: Vec<String>,
    pub tz_offset: f64,
}

fn parse_ids(text: Option<&String>, label: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for x in text.map(|s| s.as_str()).unwrap_or("").split(',') {
        let x = x.trim();
        if x.is_empty() {
            continue;
        }
        if !x.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!(".env の {label} は数字のIDをカンマ区切りで書いてください: {x:?}"));
        }
        out.push(x.to_string());
    }
    Ok(out)
}

fn save_progress(
    index_path: &Path,
    items: &[Item],
    state_path: &Path,
    state: &HashMap<String, String>,
) -> Result<(), String> {
    // 先に収集結果を保存してから、読み取り位置を進める（途中で落ちても取りこぼさない）
    let index = serde_json::to_string_pretty(items).map_err(|e| e.to_string())?;
    write_atomic(index_path, index.as_bytes()).map_err(|e| format!("{}: {e}", index_path.display()))?;
    let st = serde_json::to_string(state).map_err(|e| e.to_string())?;
    write_atomic(state_path, st.as_bytes()).map_err(|e| format!("{}: {e}", state_path.display()))
}

/// 本体。終了コード（0=成功、1=失敗あり）を返す。
pub fn run(cfg: &Config, api: &dyn Api, fetch: &(dyn Fetch + Sync)) -> i32 {
    let out = cfg.root.join("gallery");
    let media_root = out.join("media");
    if let Err(e) = fs::create_dir_all(&media_root) {
        eprintln!("{}: {e}", media_root.display());
        return 1;
    }
    let index_path = out.join("index.json");
    let state_path = out.join("state.json");
    let mut items: Vec<Item> = match load_json(&index_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut state: HashMap<String, String> = match load_json(&state_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    // 直リンク・埋め込みの候補キーも含めて復元する（filename だけだと重複する）
    let mut seen: HashSet<String> = seen_from_items(&items);

    let (channels, discovery_failed) = discover_channels(api, &cfg.guild_ids, &cfg.channel_ids);
    let mut failed = discovery_failed;
    println!("channels: {}", channels.len());

    let scanner = Scanner::new(api, fetch, media_root);
    let mut stats = Stats::default();
    for chan in &channels {
        println!("scanning #{} ...", chan.name);
        match scanner.scan_channel(chan, &mut state, &mut items, &mut seen, &mut stats) {
            Ok(true) => println!("  一部の取得に失敗したため、次回はその位置から再試行します"),
            Ok(false) => {}
            // サーバー全体の指定では、読めないチャンネルがあるのは普通。静かに飛ばす
            Err(ApiError::Http(403)) | Err(ApiError::Http(404)) if !chan.explicit => {
                println!("  skip #{}: 読めません（権限なし）", chan.name);
                continue;
            }
            Err(e) => {
                eprintln!("  skip #{}: {e}", chan.name);
                failed = true; // 途中までの進捗は state に残っているので、下で保存する
            }
        }
        if let Err(e) = save_progress(&index_path, &items, &state_path, &state) {
            eprintln!("保存に失敗しました: {e}");
            failed = true;
        }
    }

    // Message Content Intent がオフだと、本文も添付も空で返ってくる
    if stats.scanned >= 20 && stats.with_content == 0 {
        eprintln!(
            "警告: 取得した {} 件のメッセージの本文・添付・埋め込みがすべて空でした。\n\
             Developer Portal で Message Content Intent をオンにしてください（RESTでも必要です）。",
            stats.scanned
        );
        failed = true;
    }

    items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    if let Err(e) = save_progress(&index_path, &items, &state_path, &state) {
        eprintln!("保存に失敗しました: {e}");
        failed = true;
    }
    if let Err(e) = render::write_html(&out, &items, cfg.tz_offset) {
        eprintln!("index.html の書き込みに失敗しました: {e}");
        failed = true;
    }
    println!("scanned {} messages", stats.scanned);
    println!("done: {} added, {} total -> gallery/index.html", stats.added, items.len());
    i32::from(failed)
}

fn real_main() -> i32 {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let root = match exe_dir {
        Some(d) if d.join(".env").exists() => d,
        _ => PathBuf::from("."),
    };
    let env = load_env(&root);
    let token = env.get("DISCORD_TOKEN").cloned().unwrap_or_default();
    let ids = parse_ids(env.get("GUILD_IDS"), "GUILD_IDS")
        .and_then(|g| parse_ids(env.get("CHANNEL_IDS"), "CHANNEL_IDS").map(|c| (g, c)));
    let (guild_ids, channel_ids) = match ids {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let tz_offset = match env.get("TZ_OFFSET_HOURS").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None => 9.0,
        Some(s) => match s.parse::<f64>() {
            Ok(v) if v.abs() <= 14.0 => v,
            _ => {
                eprintln!(".env の TZ_OFFSET_HOURS は -14〜14 の数字で書いてください（例: 9）");
                return 1;
            }
        },
    };
    if token.is_empty()
        || token == "PASTE_YOUR_DISCORD_BOT_TOKEN_HERE"
        || (guild_ids.is_empty() && channel_ids.is_empty())
    {
        eprintln!(".env に DISCORD_TOKEN と GUILD_IDS か CHANNEL_IDS を設定してください");
        return 1;
    }
    // プロキシ経由だとプロキシ側で名前解決され公開アドレス検査を素通りできるため使わない。
    // プロキシ必須のネットワークではメディア取得が失敗し続けるので、先に知らせる
    let proxy_set = std::env::vars().any(|(k, v)| {
        matches!(k.to_lowercase().as_str(), "http_proxy" | "https_proxy" | "all_proxy") && !v.is_empty()
    }) || env.iter().any(|(k, v)| {
        matches!(k.to_lowercase().as_str(), "http_proxy" | "https_proxy" | "all_proxy") && !v.is_empty()
    });
    if proxy_set {
        eprintln!(
            "警告: プロキシ環境変数が設定されていますが、ダウンロードはSSRF対策のため\
             プロキシを使いません。プロキシ必須のネットワークではメディアを取得できません"
        );
    }
    let cfg = Config { root, guild_ids, channel_ids, tz_offset };
    let guard = net::Guard::default();
    let fetch = HttpFetch { client: net::build_client(&guard), guard };
    run(&cfg, &Discord::new(token), &fetch)
}

fn main() {
    std::process::exit(real_main());
}

#[cfg(test)]
mod tests {
    use super::*;
    use scan::testutil::*;
    use serde_json::json;

    fn config(dir: &Path) -> Config {
        Config { root: dir.to_path_buf(), guild_ids: vec!["1".into()], channel_ids: vec![], tz_offset: 9.0 }
    }

    fn guild_api() -> FakeApi {
        let mut api = FakeApi::default();
        api.guild_channels.insert(
            "1".into(),
            json!([
                {"id": "10", "type": 0, "name": "general"},
                {"id": "11", "type": 0, "name": "secret"},
                {"id": "12", "type": 5, "name": "news"},
                {"id": "13", "type": 15, "name": "art-forum"},
                {"id": "14", "type": 2, "name": "voice"},
            ]),
        );
        api.active_threads.insert("1".into(), json!({"threads": [{"id": "20", "name": "live-thread"}]}));
        api.archived.insert("10".into(), json!({"threads": [{"id": "21", "name": "old-thread",
            "thread_metadata": {"archive_timestamp": "2026-01-01T00:00:00.000000+00:00"}}], "has_more": false}));
        api.archived.insert("13".into(), json!({"threads": [{"id": "22", "name": "old-forum-post",
            "thread_metadata": {"archive_timestamp": "2026-01-02T00:00:00.000000+00:00"}}], "has_more": false}));
        api.forbidden.insert("11".into());
        for (id, base) in [("10", 100u64), ("12", 200), ("20", 300), ("21", 400), ("22", 500)] {
            api.messages.insert(
                id.into(),
                (base..base + 3).map(|i| msg(i, &format!("p{i}.png"), "hello")).collect(),
            );
        }
        api
    }

    fn read_items(dir: &Path) -> Vec<Item> {
        serde_json::from_str(&fs::read_to_string(dir.join("gallery/index.json")).unwrap()).unwrap()
    }

    #[test]
    fn discovers_text_announcement_active_archived_and_forum_threads() {
        let api = guild_api();
        let (chans, err) = discover_channels(&api, &["1".into()], &[]);
        assert!(!err);
        let mut names: Vec<_> = chans.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        // フォーラム本体(art-forum)と音声(voice)は走査しない。投稿＝スレッドは拾う
        assert_eq!(names, vec!["general", "live-thread", "news", "old-forum-post", "old-thread", "secret"]);
    }

    #[test]
    fn explicit_and_guild_duplicates_are_merged_and_marked_explicit() {
        let mut api = guild_api();
        api.channel_info.insert("10".into(), json!({"id": "10", "type": 0, "name": "general"}));
        let (chans, _) = discover_channels(&api, &["1".into()], &["10".into()]);
        assert_eq!(chans.iter().filter(|c| c.id == "10").count(), 1);
        assert!(chans.iter().find(|c| c.id == "10").unwrap().explicit);
    }

    #[test]
    fn unreadable_guild_channel_is_skipped_quietly_and_exit_code_is_0() {
        let api = guild_api();
        let fetch = FakeFetch::default();
        let d = tmpdir("run-quiet");
        assert_eq!(run(&config(&d), &api, &fetch), 0);
        assert_eq!(read_items(&d).len(), 15); // 5チャンネル×3件（secret は読めない）
        assert!(d.join("gallery/index.html").exists());
        assert!(!d.join("gallery/index.json.tmp").exists());
    }

    #[test]
    fn explicitly_requested_unreadable_channel_is_an_error_but_others_are_still_saved() {
        let mut api = guild_api();
        api.channel_info.insert("11".into(), json!({"id": "11", "type": 0, "name": "secret"}));
        api.channel_info.insert("10".into(), json!({"id": "10", "type": 0, "name": "general"}));
        let fetch = FakeFetch::default();
        let d = tmpdir("run-explicit");
        let cfg = Config { guild_ids: vec![], channel_ids: vec!["11".into(), "10".into()], ..config(&d) };
        assert_eq!(run(&cfg, &api, &fetch), 1);
        assert_eq!(read_items(&d).len(), 3);
    }

    #[test]
    fn transient_failure_recovers_on_the_next_run_without_exit_error() {
        let api = guild_api();
        let fetch = FakeFetch::default();
        fetch.transient.lock().unwrap().push("/101/".into());
        let d = tmpdir("run-retry");
        assert_eq!(run(&config(&d), &api, &fetch), 0); // 一時的な失敗はエラー終了にしない
        assert_eq!(read_items(&d).len(), 14);
        fetch.transient.lock().unwrap().clear();
        assert_eq!(run(&config(&d), &api, &fetch), 0);
        assert_eq!(read_items(&d).len(), 15);
    }

    #[test]
    fn empty_messages_trigger_the_message_content_intent_warning() {
        let mut api = FakeApi::default();
        api.guild_channels.insert("1".into(), json!([{"id": "10", "type": 0, "name": "general"}]));
        // Intent がオフのとき、content / attachments / embeds は空で返ってくる
        api.messages.insert(
            "10".into(),
            (1..=30)
                .map(|i| json!({"id": i.to_string(), "content": "", "author": {"username": "u"},
                    "timestamp": "2026-12-26T00:00:00+00:00", "attachments": [], "embeds": []}))
                .collect(),
        );
        let d = tmpdir("run-intent");
        assert_eq!(run(&config(&d), &api, &FakeFetch::default()), 1);
    }

    #[test]
    fn corrupt_index_is_never_overwritten() {
        let api = guild_api();
        let d = tmpdir("run-corrupt");
        fs::create_dir_all(d.join("gallery")).unwrap();
        fs::write(d.join("gallery/index.json"), "{ broken").unwrap();
        assert_eq!(run(&config(&d), &api, &FakeFetch::default()), 1);
        assert_eq!(fs::read_to_string(d.join("gallery/index.json")).unwrap(), "{ broken");
    }

    #[test]
    fn second_run_is_incremental_and_keeps_existing_items() {
        let mut api = guild_api();
        let fetch = FakeFetch::default();
        let d = tmpdir("run-incr");
        assert_eq!(run(&config(&d), &api, &fetch), 0);
        let first_calls = fetch.calls.lock().unwrap().len();
        api.messages.get_mut("10").unwrap().push(msg(103, "p103.png", "new"));
        assert_eq!(run(&config(&d), &api, &fetch), 0);
        assert_eq!(fetch.calls.lock().unwrap().len(), first_calls + 1);
        assert_eq!(read_items(&d).len(), 16);
    }

    #[test]
    fn id_parsing_rejects_garbage() {
        assert_eq!(parse_ids(Some(&"1, 2,".to_string()), "X").unwrap(), vec!["1", "2"]);
        assert!(parse_ids(Some(&"1,abc".to_string()), "X").is_err());
        assert!(parse_ids(None, "X").unwrap().is_empty());
    }
}
