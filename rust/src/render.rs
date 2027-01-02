//! ギャラリーHTMLの生成
use crate::model::{write_atomic, Item};
use regex::Regex;
use std::io;
use std::path::Path;

const TEMPLATE: &str = include_str!("template.html");

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// ISO8601の日時を、UTCからのずれ（時間）を適用した日付(YYYY-MM-DD)にする
pub fn local_date(created_at: &str, tz_hours: f64) -> String {
    let offset = chrono::FixedOffset::east_opt((tz_hours * 3600.0) as i32)
        .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap());
    match chrono::DateTime::parse_from_rfc3339(created_at) {
        Ok(dt) => dt.with_timezone(&offset).format("%Y-%m-%d").to_string(),
        Err(_) => created_at.chars().take(10).collect(),
    }
}

/// `{{NAME}}` を一度だけ置換する。
/// 差し込んだ文字列（投稿本文など）の中に `{{...}}` があっても、再度置換されない
/// （順番に .replace() を連ねると、後の置換が先に差し込んだ本文まで書き換えてしまう）。
fn fill_template(template: &str, values: &[(&str, String)]) -> String {
    let placeholder = Regex::new(r"\{\{([A-Z_]+)\}\}").unwrap();
    placeholder
        .replace_all(template, |c: &regex::Captures| {
            values
                .iter()
                .find(|(k, _)| *k == &c[1])
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| c[0].to_string())
        })
        .into_owned()
}

pub fn render_html(items: &[Item], tz_hours: f64) -> String {
    let mut cards = String::new();
    let mut channels: Vec<(String, usize)> = Vec::new();
    for i in items {
        match channels.iter_mut().find(|(c, _)| *c == i.channel) {
            Some((_, n)) => *n += 1,
            None => channels.push((i.channel.clone(), 1)),
        }
    }
    channels.sort_by(|a, b| b.1.cmp(&a.1));
    let n_vid = items.iter().filter(|i| i.is_video()).count();
    for (idx, i) in items.iter().enumerate() {
        let kind = if i.is_video() { "video" } else { "image" };
        let media = if kind == "video" {
            format!("<video src=\"{}\" controls preload=\"metadata\"></video>", esc(&i.file))
        } else {
            format!("<img src=\"{}\" loading=\"lazy\">", esc(&i.file))
        };
        let cap = if i.content.is_empty() { &i.filename } else { &i.content };
        cards.push_str(&format!(
            "<figure class=\"card\" data-index=\"{idx}\" data-kind=\"{kind}\" data-channel=\"{}\" data-text=\"{} {} {} {}\">\
             <div class=\"card-head\"><span class=\"author\">{}</span><span class=\"chan\">#{}</span></div>{media}\
             <figcaption>{}<br><small>{}</small></figcaption></figure>",
            esc(&i.channel), esc(cap), esc(&i.author), esc(&i.channel), esc(&i.tags.join(" ")),
            esc(&i.author), esc(&i.channel), esc(cap), esc(&local_date(&i.created_at, tz_hours))
        ));
    }
    let chan_links: String = channels
        .iter()
        .map(|(c, n)| {
            format!(
                "<button class=\"nav-item chan-item\" data-channel=\"{}\"># {} <span class=\"count\">{n}</span></button>",
                esc(c), esc(c)
            )
        })
        .collect();
    // <script> の中に埋め込むので、< > & を \u00XX にして </script> で抜けられないようにする
    let items_json = serde_json::to_string(items)
        .unwrap_or_else(|_| "[]".into())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    fill_template(
        TEMPLATE,
        &[
            ("TOTAL", items.len().to_string()),
            ("N_IMG", (items.len() - n_vid).to_string()),
            ("N_VID", n_vid.to_string()),
            ("TZ_OFFSET", format!("{tz_hours}")),
            ("CHAN_LINKS", chan_links),
            ("CARDS", cards),
            ("ITEMS_JSON", items_json),
        ],
    )
}

pub fn write_html(out: &Path, items: &[Item], tz_hours: f64) -> io::Result<()> {
    write_atomic(&out.join("index.html"), render_html(items, tz_hours).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, channel: &str, content: &str) -> Item {
        Item {
            message_id: id.into(),
            filename: format!("{id}.png"),
            file: format!("media/c/{id}.png"),
            channel: channel.into(),
            author: "u".into(),
            created_at: "2026-12-26T20:00:00+00:00".into(),
            content: content.into(),
            ..Default::default()
        }
    }

    #[test]
    fn placeholders_in_user_text_are_not_substituted() {
        // 本文や（スレッド）名に {{...}} があっても、後の置換でJSON等に化けない
        let items = vec![
            item("1", "general", "{{ITEMS_JSON}}"),
            item("2", "{{CARDS}}", "x\" onmouseover=window.__pwned=1 y=\""),
            item("3", "general", "{{TOTAL}} {{CHAN_LINKS}} {{TZ_OFFSET}}"),
        ];
        let page = render_html(&items, 9.0);
        // カード部分（<script> より前）に、JSON由来の文字が混ざっていない
        let body = &page[..page.find("<script>const ITEMS").unwrap()];
        assert!(!body.contains("\"message_id\""), "JSON leaked into the markup");
        assert!(body.contains("data-text=\"{{ITEMS_JSON}} u general \""));
        assert!(body.contains("{{TOTAL}}") && body.contains("{{CHAN_LINKS}}"));
        // 引用符は &quot; になっており、属性を壊せない
        assert!(!body.contains("\" onmouseover="));
        // カードの数もデータの数どおり（{{CARDS}} が増殖していない）
        assert_eq!(body.matches("<figure class=\"card\"").count(), 3);
    }

    #[test]
    fn embedded_json_cannot_break_out_of_the_script() {
        let items = vec![item("1", "c", "x </script><script>alert(1)</script> \u{2028}")];
        let page = render_html(&items, 9.0);
        assert!(!page.contains("</script><script>alert(1)"));
        assert!(page.contains("\\u003c/script\\u003e"));
        assert!(page.contains("\\u2028"));
        assert!(page.contains("Content-Security-Policy"));
        assert!(page.contains("rel=\"noopener noreferrer\""));
    }

    #[test]
    fn dates_use_the_configured_offset() {
        assert_eq!(local_date("2026-12-26T20:00:00+00:00", 9.0), "2026-12-27"); // UTC 20時は日本時間で翌日
        assert_eq!(local_date("2026-12-26T20:00:00.123456+00:00", 0.0), "2026-12-26");
        assert_eq!(local_date("2026-12-26T00:00:00Z", -5.0), "2026-12-25");
        assert_eq!(local_date("not a date", 9.0), "not a date");
        let page = render_html(&[item("1", "c", "x")], 9.0);
        assert!(page.contains("2026-12-27"));
        assert!(page.contains("const TZ_OFFSET=9;"));
    }

    #[test]
    fn video_and_image_counts() {
        let mut v = item("2", "c", "");
        v.file = "media/c/2.mp4".into();
        let page = render_html(&[item("1", "c", ""), v], 9.0);
        assert!(page.contains("すべて (2)") && page.contains("画像 (1)") && page.contains("動画 (1)"));
    }

    #[test]
    fn esc_escapes_all_five() {
        assert_eq!(esc("<a href=\"x\">'&"), "&lt;a href=&quot;x&quot;&gt;&#39;&amp;");
    }
}
