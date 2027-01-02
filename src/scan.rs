//! チャンネルの走査と、メッセージからのメディア保存
use crate::discord::{is_snowflake, Api, ApiError, Chan};
use crate::model::{digest12, ext_of, safe_name, Item, MEDIA_EXTS};
use crate::net::{DlError, Guard};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

/// ダウンロードの抽象化（テストで差し替える）
pub trait Fetch {
    fn fetch(&self, url: &str, dest: &std::path::Path) -> Result<(), DlError>;
}

pub struct HttpFetch {
    pub client: reqwest::blocking::Client,
    pub guard: Guard,
}

impl Fetch for HttpFetch {
    fn fetch(&self, url: &str, dest: &std::path::Path) -> Result<(), DlError> {
        crate::net::download(&self.client, &self.guard, url, dest)
    }
}

#[derive(Default, Debug)]
pub struct Stats {
    pub scanned: usize,
    pub added: usize,
    /// 本文・添付・埋め込みのどれかが空でないメッセージの数
    /// （全部空なら Message Content Intent がオフの疑い）
    pub with_content: usize,
}

/// 一時的な失敗がこの回数に達したら恒久扱い（消えたドメインで読み取り位置が永久に止まらないように）
pub const MAX_TRANSIENT_FAILURES: u32 = 5;

fn failure_count(state: &HashMap<String, String>, key: &str) -> u32 {
    state.get(&format!("__fail__:{key}")).and_then(|v| v.parse().ok()).unwrap_or(0)
}

pub struct Scanner<'a> {
    pub api: &'a dyn Api,
    pub fetch: &'a dyn Fetch,
    pub media_root: PathBuf,
    url_re: Regex,
}

fn msg_id_num(m: &Value) -> u64 {
    m["id"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0)
}

impl<'a> Scanner<'a> {
    pub fn new(api: &'a dyn Api, fetch: &'a dyn Fetch, media_root: PathBuf) -> Self {
        Scanner { api, fetch, media_root, url_re: Regex::new(r"https?://[^\s<>]+").unwrap() }
    }

    /// 1件のメッセージのメディアを保存する。
    /// やり直す価値のある失敗（タイムアウト・5xx・切断）があれば true を返す。
    /// 404・サイズ超過・内部アドレス宛のような恒久的な失敗はスキップするだけ。
    fn process_message(
        &self,
        msg: &Value,
        cname: &str,
        items: &mut Vec<Item>,
        seen: &mut HashSet<String>,
        stats: &mut Stats,
        state: &mut HashMap<String, String>,
    ) -> bool {
        let mid = msg["id"].as_str().unwrap_or("");
        let content = msg["content"].as_str().unwrap_or("");
        let author = msg["author"]["username"].as_str().unwrap_or("");
        let created = msg["timestamp"].as_str().unwrap_or("");
        let source_urls: Vec<String> =
            self.url_re.find_iter(content).map(|m| m.as_str().to_string()).collect();

        // (key, filename, download_url, label, ext)
        let mut cands: Vec<(String, String, String, String, String)> = Vec::new();
        for att in msg["attachments"].as_array().into_iter().flatten() {
            let filename = att["filename"].as_str().unwrap_or("");
            let ext = ext_of(filename);
            if MEDIA_EXTS.contains(&ext.as_str()) {
                cands.push((
                    format!("{mid}:{filename}"),
                    filename.to_string(),
                    att["url"].as_str().unwrap_or("").to_string(),
                    filename.to_string(),
                    ext,
                ));
            }
        }
        // 本文中の直リンクと、埋め込みのメディア
        let mut urls = source_urls.clone();
        for emb in msg["embeds"].as_array().into_iter().flatten() {
            for k in ["image", "video", "thumbnail"] {
                if let Some(u) = emb[k]["url"].as_str() {
                    urls.push(u.to_string());
                }
            }
        }
        for url in urls {
            let clean = url.split('?').next().unwrap_or("").trim_end_matches([')', '.', ',']).to_string();
            let ext = ext_of(&clean);
            if MEDIA_EXTS.contains(&ext.as_str()) {
                let filename = std::path::Path::new(&clean)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default();
                // 多バイト文字の途中で切って panic しないよう、文字数で切る
                let label: String = clean.chars().take(80).collect();
                cands.push((format!("{mid}:{clean}"), filename, url.clone(), label, ext));
            }
        }

        let cdir = safe_name(cname);
        let mut need_retry = false;
        for (key, filename, url, label, ext) in cands {
            if seen.contains(&key) {
                continue;
            }
            let name = format!("{}.{ext}", digest12(&key));
            let dest = self.media_root.join(&cdir).join(&name);
            if let Some(parent) = dest.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    eprintln!("  skip {label}: {e}（次回再試行します）");
                    need_retry = true;
                    continue;
                }
            }
            if failure_count(state, &key) >= MAX_TRANSIENT_FAILURES {
                // 過去に上限まで失敗したものは試さずに飛ばす（state を手で戻しても再び止まらない。
                // 再挑戦したい場合は state.json の __fail__: エントリを消す）
                eprintln!("  skip {label}: {MAX_TRANSIENT_FAILURES}回失敗したため諦めます");
                continue;
            }
            if !dest.exists() {
                match self.fetch.fetch(&url, &dest) {
                    Ok(()) => {}
                    Err(DlError::Permanent(e)) => {
                        state.remove(&format!("__fail__:{key}"));
                        eprintln!("  skip {label}: {e}");
                        continue;
                    }
                    Err(DlError::Transient(e)) => {
                        // DNS失敗・証明書エラー等は一時的な失敗として数える（回線断でも同じ
                        // エラーになるため即・恒久にはしない）。上限で恒久扱いにして位置を進める
                        let count = failure_count(state, &key) + 1;
                        state.insert(format!("__fail__:{key}"), count.to_string());
                        if count >= MAX_TRANSIENT_FAILURES {
                            eprintln!("  skip {label}: {e}（{count}回失敗したため諦めます）");
                        } else {
                            eprintln!("  skip {label}: {e}（次回再試行します {count}/{MAX_TRANSIENT_FAILURES}）");
                            need_retry = true;
                        }
                        continue;
                    }
                }
            }
            state.remove(&format!("__fail__:{key}"));
            items.push(Item {
                message_id: mid.into(),
                filename,
                file: format!("media/{cdir}/{name}"),
                channel: cname.into(),
                author: author.into(),
                created_at: created.into(),
                content: content.chars().take(2000).collect(),
                source_urls: source_urls.clone(),
                ..Default::default()
            });
            seen.insert(key);
            stats.added += 1;
        }
        need_retry
    }

    /// チャンネルを古い順に走査する。
    ///
    /// - 初回は履歴の先頭（after=0）から読む。基準なしだと最新100件しか返らない
    /// - やり直す価値のある失敗があったら、そのメッセージの手前までしか state を進めない
    ///   （次回はそこから読み直す。取得済みは seen で重複しない）
    /// - APIエラーで途中で止まっても、そこまでの進捗は state に残す
    ///
    /// 戻り値の Ok(true) は「再試行が必要な失敗があった」こと。
    pub fn scan_channel(
        &self,
        chan: &Chan,
        state: &mut HashMap<String, String>,
        items: &mut Vec<Item>,
        seen: &mut HashSet<String>,
        stats: &mut Stats,
    ) -> Result<bool, ApiError> {
        // state.json の値をそのままクエリへ埋め込まない（数字でなければ最初から読み直す）
        let saved = state.get(&chan.id).filter(|v| is_snowflake(v)).cloned();
        let mut cursor = saved.clone().unwrap_or_else(|| "0".to_string());
        let mut safe_pos = saved;
        let mut frozen = false;
        let mut error: Option<ApiError> = None;
        loop {
            let path = format!("/channels/{}/messages?limit=100&after={cursor}", chan.id);
            let mut batch = match self.api.get(&path) {
                Ok(Value::Array(m)) => m,
                Ok(_) => break,
                Err(e) => {
                    error = Some(e);
                    break;
                }
            };
            if batch.is_empty() {
                break;
            }
            // 返却順に依存せず、IDの小さい順（古い順）に処理する
            batch.sort_by_key(msg_id_num);
            let newest = batch.last().and_then(|m| m["id"].as_str()).unwrap_or("").to_string();
            // カーソルより新しいものが無ければ終わり（同じバッチが返り続けても無限ループしない）
            let cursor_num: u64 = cursor.parse().unwrap_or(u64::MAX);
            if msg_id_num(batch.last().unwrap()) <= cursor_num {
                break;
            }
            let batch_len = batch.len();
            for msg in &batch {
                stats.scanned += 1;
                let has_content = !msg["content"].as_str().unwrap_or("").is_empty()
                    || msg["attachments"].as_array().is_some_and(|a| !a.is_empty())
                    || msg["embeds"].as_array().is_some_and(|a| !a.is_empty());
                if has_content {
                    stats.with_content += 1;
                }
                if self.process_message(msg, &chan.name, items, seen, stats, state) {
                    frozen = true;
                }
                if !frozen {
                    safe_pos = msg["id"].as_str().filter(|s| is_snowflake(s)).map(|s| s.to_string());
                }
            }
            if batch_len == 100 {
                println!("  {} messages, {} added", stats.scanned, stats.added);
            }
            if newest.is_empty() || newest == cursor {
                break;
            }
            cursor = newest;
            if batch_len < 100 {
                break;
            }
        }
        if let Some(p) = safe_pos {
            state.insert(chan.id.clone(), p);
        }
        match error {
            Some(e) => Err(e),
            None => Ok(frozen),
        }
    }
}

#[cfg(test)]
pub mod testutil {
    use super::*;
    use std::cell::RefCell;
    use std::path::Path;

    pub fn msg(id: u64, filename: &str, content: &str) -> Value {
        serde_json::json!({
            "id": id.to_string(), "content": content, "author": {"username": "tester"},
            "timestamp": "2026-12-26T00:00:00.000000+00:00",
            "attachments": [{"filename": filename, "url": format!("https://cdn.example/{id}/{filename}")}],
            "embeds": []
        })
    }

    /// 偽のDiscord API。メッセージは古い順に持ち、`after` の直後から最大 limit 件を返す。
    /// 返却順は実際のAPIと同じ新しい順（`ascending_order` でテスト用に逆にできる）。
    #[derive(Default)]
    pub struct FakeApi {
        pub guild_channels: HashMap<String, Value>,
        pub active_threads: HashMap<String, Value>,
        pub archived: HashMap<String, Value>,
        pub channel_info: HashMap<String, Value>,
        pub messages: HashMap<String, Vec<Value>>,
        pub forbidden: HashSet<String>,
        pub ascending_order: bool,
        pub requests: RefCell<Vec<String>>,
    }

    impl Api for FakeApi {
        fn get(&self, path: &str) -> Result<Value, ApiError> {
            self.requests.borrow_mut().push(path.to_string());
            let (route, query) = path.split_once('?').unwrap_or((path, ""));
            let parts: Vec<&str> = route.trim_start_matches('/').split('/').collect();
            match parts.as_slice() {
                ["guilds", gid, "channels"] => self.guild_channels.get(*gid).cloned().ok_or(ApiError::Http(404)),
                ["guilds", gid, "threads", "active"] => {
                    Ok(self.active_threads.get(*gid).cloned().unwrap_or(serde_json::json!({"threads": []})))
                }
                ["channels", id, "threads", "archived", "public"] => {
                    self.archived.get(*id).cloned().ok_or(ApiError::Http(403))
                }
                ["channels", id, "messages"] => {
                    if self.forbidden.contains(*id) {
                        return Err(ApiError::Http(403));
                    }
                    let q: HashMap<&str, &str> = query.split('&').filter_map(|kv| kv.split_once('=')).collect();
                    let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(50);
                    let all = self.messages.get(*id).cloned().unwrap_or_default();
                    let mut sel: Vec<Value> = match q.get("after") {
                        Some(a) => {
                            let a: u64 = a.parse().unwrap_or(0);
                            all.into_iter().filter(|m| msg_id_num(m) > a).take(limit).collect()
                        }
                        None => {
                            let n = all.len();
                            all.into_iter().skip(n.saturating_sub(limit)).collect()
                        }
                    };
                    if !self.ascending_order {
                        sel.reverse();
                    }
                    Ok(Value::Array(sel))
                }
                ["channels", id] => self.channel_info.get(*id).cloned().ok_or(ApiError::Http(404)),
                _ => Err(ApiError::Http(404)),
            }
        }
    }

    #[derive(Default)]
    pub struct FakeFetch {
        pub transient: RefCell<Vec<String>>, // この文字列を含むURLは一時的に失敗する
        pub permanent: RefCell<Vec<String>>, // この文字列を含むURLは恒久的に失敗する
        pub calls: RefCell<Vec<String>>,
    }

    impl Fetch for FakeFetch {
        fn fetch(&self, url: &str, dest: &Path) -> Result<(), DlError> {
            self.calls.borrow_mut().push(url.to_string());
            if self.transient.borrow().iter().any(|p| url.contains(p.as_str())) {
                return Err(DlError::Transient("timed out".into()));
            }
            if self.permanent.borrow().iter().any(|p| url.contains(p.as_str())) {
                return Err(DlError::Permanent("HTTP 404".into()));
            }
            fs::write(dest, b"ok").map_err(|e| DlError::Transient(e.to_string()))
        }
    }

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dgr-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    fn chan(id: &str) -> Chan {
        Chan { id: id.into(), name: "general".into(), explicit: false }
    }

    fn run(
        api: &FakeApi,
        fetch: &FakeFetch,
        dir: &std::path::Path,
        state: &mut HashMap<String, String>,
        items: &mut Vec<Item>,
        seen: &mut HashSet<String>,
    ) -> Result<bool, ApiError> {
        let sc = Scanner::new(api, fetch, dir.join("media"));
        sc.scan_channel(&chan("10"), state, items, seen, &mut Stats::default())
    }

    #[test]
    fn first_run_reads_the_whole_history_not_just_the_latest_100() {
        for ascending in [false, true] {
            let mut api = FakeApi { ascending_order: ascending, ..Default::default() };
            api.messages.insert("10".into(), (1001..=1250).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
            let fetch = FakeFetch::default();
            let d = tmpdir("full");
            let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
            run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
            assert_eq!(items.len(), 250, "ascending={ascending}");
            assert_eq!(state["10"], "1250");
            // 初回の最初のリクエストは after=0（アンカー無しだと最新100件しか返らない）
            assert!(api.requests.borrow()[0].ends_with("after=0"), "{:?}", api.requests.borrow()[0]);
        }
    }

    #[test]
    fn second_run_only_fetches_new_messages() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=3).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        let d = tmpdir("incr");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        api.messages.get_mut("10").unwrap().push(msg(4, "p4.png", ""));
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        assert_eq!(fetch.calls.borrow().len(), 4); // 1〜3は再取得しない
        assert_eq!(items.len(), 4);
        assert_eq!(state["10"], "4");
    }

    #[test]
    fn transient_failure_freezes_state_and_is_retried_without_duplicates() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=3).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        fetch.transient.borrow_mut().push("/2/".into());
        let d = tmpdir("retry");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        assert!(run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "1"); // 失敗した2の手前まで
        let mut ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["1", "3"]);
        fetch.transient.borrow_mut().clear();
        assert!(!run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "3");
        let mut ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["1", "2", "3"]); // 3 は重複しない
    }

    #[test]
    fn dead_link_gives_up_after_max_transient_failures() {
        // 消えたドメインの直リンクで読み取り位置が永久に止まらないこと
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=3).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        fetch.transient.borrow_mut().push("/1/".into());
        let d = tmpdir("dead");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        for _ in 0..MAX_TRANSIENT_FAILURES - 1 {
            assert!(run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
            assert!(!state.contains_key("10")); // まだ位置は進まない
        }
        // 上限に達した回で恒久扱いになり、位置が最後まで進む
        assert!(!run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "3");
        let mut ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["2", "3"]);
        // state を手で戻しても、失敗回数が残っているので再び止まらない（試行もしない）
        let mut rewound: HashMap<String, String> =
            state.iter().filter(|(k, _)| k.starts_with("__fail__:")).map(|(k, v)| (k.clone(), v.clone())).collect();
        let before = fetch.calls.borrow().len();
        assert!(!run(&api, &fetch, &d, &mut rewound, &mut items, &mut seen).unwrap());
        assert_eq!(fetch.calls.borrow().len(), before);
    }

    #[test]
    fn permanent_failure_does_not_block_progress() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=2).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        fetch.permanent.borrow_mut().push("/1/".into());
        let d = tmpdir("perm");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        assert!(!run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "2");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn api_error_midway_keeps_the_progress_made_so_far() {
        struct Flaky(FakeApi);
        impl Api for Flaky {
            fn get(&self, path: &str) -> Result<Value, ApiError> {
                // 2回目以降の messages 取得は失敗させる
                if path.contains("/messages") && self.0.requests.borrow().iter().filter(|p| p.contains("/messages")).count() >= 1 {
                    self.0.requests.borrow_mut().push(path.to_string());
                    return Err(ApiError::Http(500));
                }
                self.0.get(path)
            }
        }
        let mut inner = FakeApi::default();
        inner.messages.insert("10".into(), (1..=150).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let api = Flaky(inner);
        let fetch = FakeFetch::default();
        let d = tmpdir("midway");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        let sc = Scanner::new(&api, &fetch, d.join("media"));
        let r = sc.scan_channel(&chan("10"), &mut state, &mut items, &mut seen, &mut Stats::default());
        assert!(r.is_err());
        assert_eq!(items.len(), 100);
        assert_eq!(state["10"], "100"); // 最初の100件ぶんは進捗として残る
    }

    #[test]
    fn existing_file_is_not_downloaded_again() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![msg(1, "a.png", "")]);
        let fetch = FakeFetch::default();
        let d = tmpdir("exists");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        let (mut state2, mut items2, mut seen2) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state2, &mut items2, &mut seen2).unwrap(); // indexもstateも無い状態から再構築
        assert_eq!(fetch.calls.borrow().len(), 1);
        assert_eq!(items2.len(), 1);
    }

    #[test]
    fn source_urls_come_from_the_full_text() {
        let long = format!("{} https://x.com/someone/status/1", "a".repeat(500));
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![msg(1, "a.png", &long)]);
        let fetch = FakeFetch::default();
        let d = tmpdir("urls");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        assert_eq!(items[0].source_urls, vec!["https://x.com/someone/status/1"]);
    }

    #[test]
    fn multibyte_url_label_does_not_panic() {
        // 80バイト目が多バイト文字の途中になる直リンク（旧実装は &str をバイトで切って panic した）
        let url = format!("https://example.com/{}.png", "あ".repeat(60));
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![msg(1, "none.txt", &url)]);
        let fetch = FakeFetch::default();
        fetch.permanent.borrow_mut().push("example.com".into()); // ラベルを表示するエラー経路を通す
        let d = tmpdir("mb");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
    }

    #[test]
    fn embed_and_direct_link_media_are_saved() {
        let mut m = msg(1, "note.txt", "see https://img.example/a.jpg?x=1).");
        m["embeds"] = serde_json::json!([{"thumbnail": {"url": "https://img.example/t.png"}}]);
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![m]);
        let fetch = FakeFetch::default();
        let d = tmpdir("embed");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        let mut names: Vec<_> = items.iter().map(|i| i.filename.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["a.jpg", "t.png"]);
    }

    #[test]
    fn invalid_saved_cursor_is_not_put_into_the_query() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![msg(1, "a.png", "")]);
        let fetch = FakeFetch::default();
        let d = tmpdir("cursor");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        state.insert("10".to_string(), "0&limit=1".to_string());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        assert!(api.requests.borrow()[0].ends_with("after=0"), "{:?}", api.requests.borrow()[0]);
        assert_eq!(state["10"], "1");
    }

    #[test]
    fn replayed_batch_does_not_loop_forever() {
        struct Replay;
        impl Api for Replay {
            fn get(&self, _path: &str) -> Result<Value, ApiError> {
                // after を無視して常に同じ100件を返す壊れたAPI
                Ok(Value::Array(
                    (1..=100u64)
                        .map(|i| serde_json::json!({"id": i.to_string(), "content": "",
                            "author": {"username": "u"}, "timestamp": "2026-12-26T00:00:00+00:00",
                            "attachments": [], "embeds": []}))
                        .collect(),
                ))
            }
        }
        let fetch = FakeFetch::default();
        let d = tmpdir("replay");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        let sc = Scanner::new(&Replay, &fetch, d.join("media"));
        let mut stats = Stats::default();
        sc.scan_channel(&chan("10"), &mut state, &mut items, &mut seen, &mut stats).unwrap();
        assert_eq!(stats.scanned, 100);
        assert_eq!(state["10"], "100");
    }
}
