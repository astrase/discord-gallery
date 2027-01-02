//! チャンネルの走査と、メッセージからのメディア保存
use crate::discord::{is_snowflake, Api, ApiError, Chan};
use crate::model::{digest12, ext_of, safe_name, Item, MEDIA_EXTS};
use crate::net::{DlError, Guard};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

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

/// メディアダウンロードの同時実行数の上限。Discord API の呼び出しは順次実行のまま、
/// メディア取得だけを並列化する（遅い直リンク1件で全体が止まらないように）。
/// CDN への負荷とレート制限を考えて控えめな値にする。
pub const MAX_PARALLEL_DOWNLOADS: usize = 6;

fn failure_count(state: &HashMap<String, String>, key: &str) -> u32 {
    state.get(&format!("__fail__:{key}")).and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// 直リンク・埋め込みURLの候補キー用に、クエリと文末の句読点を取り除く
fn clean_url(url: &str) -> String {
    url.split('?').next().unwrap_or("").trim_end_matches([')', '.', ',']).to_string()
}

/// 既存 index から「取得済み」キーを復元する。
///
/// 候補キーは添付が `message_id:filename`、直リンク・埋め込みが
/// `message_id:URL` で、index の filename だけでは後者を復元できない
/// （frozen で読み直したときに Existing 判定で重複 item が増えていた）。
/// そのため、本文URLから直リンクキーを、保存ファイル名（キーの digest から
/// 決まるので埋め込みでも一致する）から `file:<name>` キーも入れる。
pub fn seen_from_items(items: &[Item]) -> HashSet<String> {
    let mut seen = HashSet::new();
    for i in items {
        seen.insert(format!("{}:{}", i.message_id, i.filename));
        for url in &i.source_urls {
            let clean = clean_url(url);
            if MEDIA_EXTS.contains(&ext_of(&clean).as_str()) {
                seen.insert(format!("{}:{clean}", i.message_id));
            }
        }
        if let Some(name) = std::path::Path::new(&i.file).file_name() {
            seen.insert(format!("file:{}", name.to_string_lossy()));
        }
    }
    seen
}

pub struct Scanner<'a> {
    pub api: &'a dyn Api,
    pub fetch: &'a (dyn Fetch + Sync),
    pub media_root: PathBuf,
    /// ダウンロードの同時実行数（1 で従来どおり順次実行）
    pub parallelism: usize,
    url_re: Regex,
}

/// 1バッチ分の取得計画。ダウンロードは並列に実行し、結果の適用（items / seen /
/// 失敗回数 / 読み取り位置）は元の順序どおり順次行う。
struct Plan {
    msg_idx: usize,
    key: String,
    /// 保存ファイル名（digest から決まる）。seen の `file:<name>` キー用
    name: String,
    label: String,
    action: PlanAction,
}

enum PlanAction {
    Download { url: String, dest: PathBuf, item: Item },
    /// ファイルが既にあるのでダウンロード不要
    Existing { item: Item },
    /// 保存先フォルダを作れなかった等、次回再試行する失敗
    SkipRetry(String),
    /// 過去に上限まで失敗したので試さずに飛ばす
    SkipGivenUp,
}

/// ダウンロードジョブを最大 `parallelism` 並列で実行し、ジョブと同じ順序で結果を返す。
fn run_downloads(
    fetch: &(dyn Fetch + Sync),
    jobs: &[(String, PathBuf)],
    parallelism: usize,
) -> Vec<Result<(), DlError>> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let workers = parallelism.max(1).min(jobs.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<(), DlError>>>> =
        Mutex::new((0..jobs.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= jobs.len() {
                    break;
                }
                let r = fetch.fetch(&jobs[i].0, &jobs[i].1);
                results.lock().unwrap()[i] = Some(r);
            });
        }
    });
    results.into_inner().unwrap().into_iter().map(|r| r.expect("全ジョブの結果が揃う")).collect()
}

fn msg_id_num(m: &Value) -> u64 {
    m["id"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0)
}

impl<'a> Scanner<'a> {
    pub fn new(api: &'a dyn Api, fetch: &'a (dyn Fetch + Sync), media_root: PathBuf) -> Self {
        Scanner {
            api,
            fetch,
            media_root,
            parallelism: MAX_PARALLEL_DOWNLOADS,
            url_re: Regex::new(r"https?://[^\s<>]+").unwrap(),
        }
    }

    /// メッセージから保存候補を集める。(source_urls, [(key, filename, url, label, ext)])
    fn candidates(&self, msg: &Value) -> (Vec<String>, Vec<(String, String, String, String, String)>) {
        let mid = msg["id"].as_str().unwrap_or("");
        let content = msg["content"].as_str().unwrap_or("");
        let source_urls: Vec<String> =
            self.url_re.find_iter(content).map(|m| m.as_str().to_string()).collect();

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
            let clean = clean_url(&url);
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
        (source_urls, cands)
    }

    /// 1バッチ（最大100メッセージ）のメディアを保存する。
    /// ダウンロードだけを並列化し、結果の適用は元の順序どおり行うので、
    /// items の並び・失敗回数・読み取り位置（frozen）の意味は順次実行時と同じ。
    /// 戻り値はメッセージごとの「やり直す価値のある失敗があったか」。
    fn process_batch(
        &self,
        batch: &[Value],
        cname: &str,
        items: &mut Vec<Item>,
        seen: &mut HashSet<String>,
        stats: &mut Stats,
        state: &mut HashMap<String, String>,
    ) -> Vec<bool> {
        let cdir = safe_name(cname);
        // 1. 計画を立てる（重複・諦め済み・既存ファイルはここで判定する）
        let mut plans: Vec<Plan> = Vec::new();
        let mut pending: HashSet<String> = HashSet::new();
        for (msg_idx, msg) in batch.iter().enumerate() {
            let mid = msg["id"].as_str().unwrap_or("");
            let content = msg["content"].as_str().unwrap_or("");
            let author = msg["author"]["username"].as_str().unwrap_or("");
            let created = msg["timestamp"].as_str().unwrap_or("");
            let (source_urls, cands) = self.candidates(msg);
            for (key, filename, url, label, ext) in cands {
                let name = format!("{}.{ext}", digest12(&key));
                // 取得済み、または同じバッチ内で既に計画済み（重複した添付・埋め込み）は飛ばす。
                // 同じキーを1バッチで2回試すと失敗回数が二重に数えられてしまうため。
                // file:<name> は、index から候補キーを復元できない埋め込み等の照合用
                if seen.contains(&key) || seen.contains(&format!("file:{name}")) || !pending.insert(key.clone()) {
                    continue;
                }
                let dest = self.media_root.join(&cdir).join(&name);
                let item = Item {
                    message_id: mid.into(),
                    filename,
                    file: format!("media/{cdir}/{name}"),
                    channel: cname.into(),
                    author: author.into(),
                    created_at: created.into(),
                    content: content.chars().take(2000).collect(),
                    source_urls: source_urls.clone(),
                    ..Default::default()
                };
                let action = if let Some(parent) = dest.parent() {
                    match fs::create_dir_all(parent) {
                        Err(e) => PlanAction::SkipRetry(e.to_string()),
                        // 諦め済みでもファイルが存在すれば item を復旧する
                        // （手動でファイルを置いた場合など）
                        Ok(()) if dest.exists() => PlanAction::Existing { item },
                        Ok(()) if failure_count(state, &key) >= MAX_TRANSIENT_FAILURES => {
                            // 過去に上限まで失敗したものは試さずに飛ばす（state を手で戻しても
                            // 再び止まらない。再挑戦したい場合は state.json の __fail__: を消す）
                            PlanAction::SkipGivenUp
                        }
                        Ok(()) => PlanAction::Download { url, dest, item },
                    }
                } else if dest.exists() {
                    PlanAction::Existing { item }
                } else {
                    PlanAction::Download { url, dest, item }
                };
                plans.push(Plan { msg_idx, key, name, label, action });
            }
        }

        // 2. ダウンロードだけを並列実行する
        let jobs: Vec<(String, PathBuf)> = plans
            .iter()
            .filter_map(|p| match &p.action {
                PlanAction::Download { url, dest, .. } => Some((url.clone(), dest.clone())),
                _ => None,
            })
            .collect();
        let mut results = run_downloads(self.fetch, &jobs, self.parallelism).into_iter();

        // 3. 結果を元の順序で適用する
        let mut need_retry = vec![false; batch.len()];
        for plan in plans {
            let Plan { msg_idx, key, name, label, action } = plan;
            let item = match action {
                PlanAction::SkipRetry(e) => {
                    eprintln!("  skip {label}: {e}（次回再試行します）");
                    need_retry[msg_idx] = true;
                    continue;
                }
                PlanAction::SkipGivenUp => {
                    eprintln!("  skip {label}: {MAX_TRANSIENT_FAILURES}回失敗したため諦めます");
                    continue;
                }
                PlanAction::Existing { item } => item,
                PlanAction::Download { item, .. } => match results.next().expect("ジョブ数と一致する") {
                    Ok(()) => item,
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
                            need_retry[msg_idx] = true;
                        }
                        continue;
                    }
                },
            };
            state.remove(&format!("__fail__:{key}"));
            items.push(item);
            seen.insert(key);
            seen.insert(format!("file:{name}"));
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
            }
            // ダウンロードはバッチ内で並列化し、読み取り位置の判定は元の順序で行う
            let retries = self.process_batch(&batch, &chan.name, items, seen, stats, state);
            for (msg, retry) in batch.iter().zip(retries) {
                if retry {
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
        pub transient: Mutex<Vec<String>>, // この文字列を含むURLは一時的に失敗する
        pub permanent: Mutex<Vec<String>>, // この文字列を含むURLは恒久的に失敗する
        pub calls: Mutex<Vec<String>>,
    }

    impl Fetch for FakeFetch {
        fn fetch(&self, url: &str, dest: &Path) -> Result<(), DlError> {
            self.calls.lock().unwrap().push(url.to_string());
            if self.transient.lock().unwrap().iter().any(|p| url.contains(p.as_str())) {
                return Err(DlError::Transient("timed out".into()));
            }
            if self.permanent.lock().unwrap().iter().any(|p| url.contains(p.as_str())) {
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
        assert_eq!(fetch.calls.lock().unwrap().len(), 4); // 1〜3は再取得しない
        assert_eq!(items.len(), 4);
        assert_eq!(state["10"], "4");
    }

    #[test]
    fn transient_failure_freezes_state_and_is_retried_without_duplicates() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=3).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        fetch.transient.lock().unwrap().push("/2/".into());
        let d = tmpdir("retry");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        assert!(run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "1"); // 失敗した2の手前まで
        let mut ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["1", "3"]);
        fetch.transient.lock().unwrap().clear();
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
        fetch.transient.lock().unwrap().push("/1/".into());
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
        let before = fetch.calls.lock().unwrap().len();
        assert!(!run(&api, &fetch, &d, &mut rewound, &mut items, &mut seen).unwrap());
        assert_eq!(fetch.calls.lock().unwrap().len(), before);
    }

    #[test]
    fn permanent_failure_does_not_block_progress() {
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=2).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        fetch.permanent.lock().unwrap().push("/1/".into());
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
        assert_eq!(fetch.calls.lock().unwrap().len(), 1);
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
        fetch.permanent.lock().unwrap().push("example.com".into()); // ラベルを表示するエラー経路を通す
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
    fn direct_link_and_embed_not_duplicated_on_reread_after_restart() {
        // seen を index から復元し直して読み直しても（frozen 後の再実行・再起動）、
        // 直リンク・埋め込みの item が重複しないこと
        let mut m = msg(1, "note.txt", "see https://img.example/a.jpg?x=1).");
        m["embeds"] = serde_json::json!([{"thumbnail": {"url": "https://img.example/t.png"}}]);
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![m]);
        let fetch = FakeFetch::default();
        let d = tmpdir("dup-reread");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap();
        assert_eq!(items.len(), 2);
        let calls = fetch.calls.lock().unwrap().len();
        // 再起動相当: seen は index から復元、state は frozen で進んでいない想定
        let mut seen2 = seen_from_items(&items);
        let mut state2 = HashMap::new();
        run(&api, &fetch, &d, &mut state2, &mut items, &mut seen2).unwrap();
        assert_eq!(items.len(), 2); // 重複しない
        assert_eq!(fetch.calls.lock().unwrap().len(), calls); // 再取得もしない
    }

    #[test]
    fn given_up_item_recovers_when_file_exists() {
        // 諦め済み（失敗上限）でもファイルが存在すれば item を復旧すること
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![msg(1, "a.png", "")]);
        let fetch = FakeFetch::default();
        let d = tmpdir("givenup-recover");
        let dest = d.join("media").join("general").join(format!("{}.png", digest12("1:a.png")));
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"ok").unwrap();
        let mut state: HashMap<String, String> =
            HashMap::from([("__fail__:1:a.png".to_string(), MAX_TRANSIENT_FAILURES.to_string())]);
        let (mut items, mut seen) = (Vec::new(), HashSet::new());
        assert!(!run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(items.len(), 1);
        assert_eq!(fetch.calls.lock().unwrap().len(), 0); // ダウンロードはしない
        assert!(!state.contains_key("__fail__:1:a.png")); // 失敗回数は消える
        assert_eq!(state["10"], "1");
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
    fn downloads_run_in_parallel_capped_and_items_keep_original_order() {
        use std::sync::atomic::AtomicUsize;
        struct SlowFetch {
            current: AtomicUsize,
            max_seen: AtomicUsize,
        }
        impl Fetch for SlowFetch {
            fn fetch(&self, _url: &str, dest: &std::path::Path) -> Result<(), DlError> {
                let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_seen.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(50));
                self.current.fetch_sub(1, Ordering::SeqCst);
                fs::write(dest, b"ok").map_err(|e| DlError::Transient(e.to_string()))
            }
        }
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=18).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = SlowFetch { current: AtomicUsize::new(0), max_seen: AtomicUsize::new(0) };
        let d = tmpdir("parallel");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        let sc = Scanner::new(&api, &fetch, d.join("media"));
        sc.scan_channel(&chan("10"), &mut state, &mut items, &mut seen, &mut Stats::default()).unwrap();
        let max_seen = fetch.max_seen.load(Ordering::SeqCst);
        assert!(max_seen > 1, "並列に実行されていない: max={max_seen}");
        assert!(max_seen <= MAX_PARALLEL_DOWNLOADS, "上限を超えた: max={max_seen}");
        // 完了順ではなく元のメッセージ順に items へ入る
        let ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        assert_eq!(ids, (1..=18).map(|i| i.to_string()).collect::<Vec<_>>());
        assert_eq!(state["10"], "18");
    }

    #[test]
    fn parallelism_one_is_sequential() {
        use std::sync::atomic::AtomicUsize;
        struct SlowFetch {
            current: AtomicUsize,
            max_seen: AtomicUsize,
        }
        impl Fetch for SlowFetch {
            fn fetch(&self, _url: &str, dest: &std::path::Path) -> Result<(), DlError> {
                let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_seen.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(10));
                self.current.fetch_sub(1, Ordering::SeqCst);
                fs::write(dest, b"ok").map_err(|e| DlError::Transient(e.to_string()))
            }
        }
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=5).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = SlowFetch { current: AtomicUsize::new(0), max_seen: AtomicUsize::new(0) };
        let d = tmpdir("seq");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        let mut sc = Scanner::new(&api, &fetch, d.join("media"));
        sc.parallelism = 1;
        sc.scan_channel(&chan("10"), &mut state, &mut items, &mut seen, &mut Stats::default()).unwrap();
        assert_eq!(fetch.max_seen.load(Ordering::SeqCst), 1);
        assert_eq!(items.len(), 5);
    }

    #[test]
    fn parallel_failures_count_once_and_freeze_at_the_first_failure() {
        // 並列実行でも失敗回数の数え方と読み取り位置の止まり方は順次実行と同じ
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), (1..=6).map(|i| msg(i, &format!("p{i}.png"), "")).collect());
        let fetch = FakeFetch::default();
        fetch.transient.lock().unwrap().extend(["/2/".to_string(), "/5/".to_string()]);
        fetch.permanent.lock().unwrap().push("/4/".into());
        let d = tmpdir("parfail");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        assert!(run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "1"); // 最初に失敗した2の手前まで
        let ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        assert_eq!(ids, vec!["1", "3", "6"]); // 元の順序のまま、失敗分だけ抜ける
        assert_eq!(state["__fail__:2:p2.png"], "1");
        assert_eq!(state["__fail__:5:p5.png"], "1");
        assert!(!state.contains_key("__fail__:4:p4.png")); // 恒久失敗は数えない
        // 次回は失敗分だけ再試行して最後まで進む
        fetch.transient.lock().unwrap().clear();
        assert!(!run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(state["10"], "6");
        let mut ids: Vec<_> = items.iter().map(|i| i.message_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["1", "2", "3", "5", "6"]);
        assert!(!state.keys().any(|k| k.starts_with("__fail__:")));
    }

    #[test]
    fn duplicate_candidate_in_one_batch_is_attempted_once() {
        // 同じ添付が重複していても、1バッチで2回試して失敗回数を二重に数えない
        let mut m = msg(1, "a.png", "");
        m["attachments"] = serde_json::json!([
            {"filename": "a.png", "url": "https://cdn.example/1/a.png"},
            {"filename": "a.png", "url": "https://cdn.example/1/a.png"}
        ]);
        let mut api = FakeApi::default();
        api.messages.insert("10".into(), vec![m]);
        let fetch = FakeFetch::default();
        fetch.transient.lock().unwrap().push("/1/".into());
        let d = tmpdir("dup");
        let (mut state, mut items, mut seen) = (HashMap::new(), Vec::new(), HashSet::new());
        assert!(run(&api, &fetch, &d, &mut state, &mut items, &mut seen).unwrap());
        assert_eq!(fetch.calls.lock().unwrap().len(), 1);
        assert_eq!(state["__fail__:1:a.png"], "1");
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
