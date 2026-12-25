//! Offline pages and the streaming chat ZIP.
use crate::{
    ChatSource, ExportWindow, HtmlExportOptions, MEDIA_KINDS, Value, export_names, invalid,
    media::{self, MediaSource, Skip},
    message, nonempty, spool,
    text::esc,
    zip::Zip,
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Write},
};

pub const MAX_MESSAGES_PER_PAGE: usize = 1000;
pub const MAX_PLAYERS_PER_PAGE: usize = 40;
pub const STYLE: &str = include_str!("../assets/style.css");
const HEAD: &str = include_str!("../assets/head.html");

pub fn safe_top_name(name: &str) -> String {
    let safe = crate::safe_component(name);
    let short = safe[..safe.floor_char_boundary(100)].trim();
    if short.is_empty() {
        "chat".into()
    } else {
        short.into()
    }
}
// Most messages have a signed 32-bit Telegram id. Keeping the page in
// another four bytes halves the common entry size on 64-bit hosts. Preserve
// larger identifiers from imported archives without a lossy cast.
#[derive(Default)]
struct ReplyPages {
    telegram: HashMap<i32, u32>,
    other: HashMap<i64, usize>,
}
impl ReplyPages {
    fn insert(&mut self, id: i64, page: usize) {
        if let (Ok(key), Ok(number)) = (i32::try_from(id), u32::try_from(page)) {
            self.telegram.insert(key, number);
        } else {
            self.other.insert(id, page);
        }
    }
    fn get(&self, id: i64) -> Option<usize> {
        if !self.other.is_empty()
            && let Some(page) = self.other.get(&id)
        {
            return Some(*page);
        }
        self.telegram
            .get(&i32::try_from(id).ok()?)
            .map(|&n| n as usize)
    }
}

fn page_file(page: usize) -> String {
    if page == 1 {
        "messages.html".into()
    } else {
        format!("messages{page}.html")
    }
}

pub fn render_page(title: &str, body: &str, page: usize, has_next: bool) -> String {
    let title = esc(title);
    let mut nav = String::from(r#"<div class="page_nav"><a href="index.html">Index</a>"#);
    if page > 1 {
        nav.push_str(&format!(
            r#" <a href="{}">Previous page</a>"#,
            page_file(page - 1)
        ));
    }
    if has_next {
        nav.push_str(&format!(
            r#" <a href="{}">Next page</a>"#,
            page_file(page + 1)
        ));
    }
    nav.push_str("</div>");
    let head = HEAD.replace("{title}", &title);
    format!(
        r#"{head}<div class="page_wrap"><div class="page_header"><div class="content"><div class="text bold">{title}</div></div></div>
{nav}
<div class="page_body chat_page"><div class="history">
{body}</div></div>
{nav}
</div>
</body>
</html>
"#
    )
}

#[derive(Default, Debug)]
pub struct PageInfo {
    pub first: String,
    pub last: String,
    pub count: usize,
}
#[derive(Default, Debug)]
pub struct Summary {
    pub pages: Vec<PageInfo>,
    pub skipped: BTreeMap<Skip, usize>,
    pub files: usize,
}
impl Summary {
    pub fn render_index(
        &self,
        title: &str,
        filters: Option<&Value>,
        options: &HtmlExportOptions,
        version: &str,
        at: Timestamp,
    ) -> String {
        let title = esc(title);
        let head = HEAD.replace("{title}", &title);
        let mut lines = vec![
            format!(
                r#"<div class="page_header"><div class="content"><div class="text bold">{title}</div></div></div>"#
            ),
            r#"<div class="page_body index">"#.into(),
            format!(
                "<p>Exported {} UTC by Archive-TG {}.</p>",
                at.strftime("%Y-%m-%d %H:%M:%S"),
                esc(version)
            ),
        ];
        if let Some(f) = filters.and_then(Value::as_object).filter(|f| !f.is_empty()) {
            let parts: Vec<_> = f
                .iter()
                .filter_map(|(k, v)| Some(format!("{}: {}", esc(k), esc(nonempty(v)?))))
                .collect();
            lines.push(format!(r#"<p class="filters"><strong>Filtered export, not the full history.</strong> {}</p>"#,parts.join("; ")));
        } else {
            lines.push(r#"<p class="filters">The whole history the archive holds.</p>"#.into());
        }
        if options.media.is_empty() {
            lines.push("<p>Media included: none (text only).</p>".into());
        } else {
            let kinds = MEDIA_KINDS
                .into_iter()
                .filter(|k| options.media.contains(k))
                .collect::<Vec<_>>()
                .join(", ");
            let mode = if options.players {
                "Players inside the page"
            } else {
                "Links to the files"
            };
            lines.push(format!(
                "<p>Media included: {kinds}. Files up to {} MB. {mode}. {} file{} copied.</p>",
                options.max_file_bytes >> 20,
                self.files,
                plural(self.files)
            ));
        }
        if !self.skipped.is_empty() {
            let items: String = self
                .skipped
                .iter()
                .map(|(reason, n)| format!("<li>{}: {n}</li>", esc(&reason.label(options))))
                .collect();
            lines.push(format!(
                r#"<p>Media shown without its file:</p><ul class="skip_counts">{items}</ul>"#
            ));
        }
        if self.pages.iter().any(|p| p.count > 0) {
            let rows:String=self.pages.iter().enumerate().map(|(i,p)|{
                let n=i+1;
                format!(r#"<li><a href="{}">Page {n}</a> <span class="details">{} to {}, {} message{}</span></li>"#,
                    page_file(n),esc(&p.first),esc(&p.last),p.count,plural(p.count))
            }).collect();
            lines.push(format!(r#"<ol class="pages">{rows}</ol>"#));
        } else {
            lines.push(
                r#"<p><a href="messages.html">messages.html</a>: no messages in this export.</p>"#
                    .into(),
            );
        }
        lines.push("</div>".into());
        format!(
            "{head}<div class=\"page_wrap\">{}</div>\n</body>\n</html>\n",
            lines.join("\n")
        )
    }
}
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[derive(Default)]
struct Page {
    body: String,
    info: PageInfo,
    players: usize,
    last_day: Option<Date>,
}
impl Page {
    fn close(
        &mut self,
        zip: &mut Zip<impl Write>,
        summary: &mut Summary,
        title: &str,
        next: bool,
    ) -> io::Result<()> {
        let page = std::mem::take(self);
        summary.pages.push(page.info);
        let n = summary.pages.len();
        zip.text(&page_file(n), &render_page(title, &page.body, n, next))
    }
}

/// Server or command context, including the application version printed in the index.
pub struct HtmlExport<'a> {
    pub options: &'a HtmlExportOptions,
    pub timezone: TimeZone,
    pub version: &'a str,
    pub media: &'a mut dyn MediaSource,
}
impl HtmlExport<'_> {
    pub fn write(
        &mut self,
        source: &mut dyn ChatSource,
        chat: &Value,
        window: &ExportWindow,
        out: &mut impl Write,
    ) -> io::Result<Summary> {
        let query = window.query(chat)?;
        let rows = source.messages(query, true)?;
        let rows = spool(
            crate::checked_rows(rows, Some(query.account_id), Some(query.chat_id)),
            false,
            |_| {},
        )?;
        let (title, safe) = export_names(chat);
        let mut zip = Zip::new(
            io::BufWriter::with_capacity(crate::CHUNK, out),
            format!("ChatExport_{}/", safe_top_name(&safe)),
        );
        let mut summary = Summary::default();
        let mut page = Page::default();
        let mut files = media::Files::default();
        let mut targets = ReplyPages::default();
        for row in rows {
            let msg = row?;
            let id = msg["id"]
                .as_i64()
                .ok_or_else(|| invalid("Missing message id"))?;
            let plans = media::plan(
                &msg,
                id,
                query.account_id,
                query.chat_id,
                self.options,
                self.media,
            );
            let players = plans.iter().filter(|p| p.has_player()).count();
            if page.info.count > 0
                && (page.info.count >= MAX_MESSAGES_PER_PAGE
                    || page.players + players > MAX_PLAYERS_PER_PAGE)
            {
                page.close(&mut zip, &mut summary, title, true)?;
            }
            targets.insert(id, summary.pages.len() + 1);
            let reply = msg["reply_to"].as_i64().and_then(|target| {
                Some(format!(
                    "{}#go_to_message{target}",
                    page_file(targets.get(target)?)
                ))
            });
            let media = files.copy(
                plans,
                &msg,
                self.options,
                self.media,
                &mut zip,
                &mut summary.skipped,
            )?;
            let when = message::local(&msg["date"], &self.timezone);
            if let Some(z) = &when {
                let label = z.strftime("%d.%m.%Y %H:%M").to_string();
                if page.info.count == 0 {
                    page.info.first = label.clone();
                }
                page.info.last = label;
                if page.last_day != Some(z.date()) {
                    page.body.push_str(&format!("<div class=\"day_separator\"><div class=\"body details\">{} {}</div></div>\n",z.day(),z.strftime("%B %Y")));
                    page.last_day = Some(z.date());
                }
            }
            page.body.push_str(&message::render(
                &msg,
                id,
                &self.timezone,
                when.as_ref(),
                reply,
                &media,
            ));
            page.info.count += 1;
            page.players += players;
        }
        page.close(&mut zip, &mut summary, title, false)?;
        summary.files = files.count();
        zip.text("css/style.css", STYLE)?;
        zip.text(
            "index.html",
            &summary.render_index(
                title,
                window.filters().as_ref(),
                self.options,
                self.version,
                Timestamp::now(),
            ),
        )?;
        zip.finish()?;
        Ok(summary)
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;
    #[test]
    fn reply_targets_keep_imported_ids_distinct() {
        let mut pages = ReplyPages::default();
        for (key, page) in [(1, 1), ((1_i64 << 32) + 1, 2), (-1, 3), (i64::MAX, 4)] {
            pages.insert(key, page);
        }
        assert_eq!(pages.get(1), Some(1));
        assert_eq!(pages.get((1_i64 << 32) + 1), Some(2));
        assert_eq!(pages.get(-1), Some(3));
        assert_eq!(pages.get(i64::MAX), Some(4));
        assert_eq!(pages.get(2), None);
    }
}
