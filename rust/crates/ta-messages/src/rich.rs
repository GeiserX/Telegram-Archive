use crate::{items, kind, nonempty, snake_case};
use serde_json::{Value, json};
use std::cmp::Reverse;

fn entity(node: &Value) -> Option<Value> {
    let name = kind(node).strip_prefix("MessageEntity")?;
    let offset = node["offset"].as_i64()?;
    let length = node["length"].as_i64()?;
    if offset < 0 || length <= 0 {
        return None;
    }
    let tag = match name {
        "Strike" => "strikethrough".to_owned(),
        _ => snake_case(name),
    };
    let mut record = json!({"type":tag,"offset":offset,"length":length});
    for key in ["url", "language"] {
        if let Some(s) = nonempty(&node[key]) {
            record[key] = s.into();
        }
    }
    for key in ["user_id", "document_id"] {
        if let Some(id) = node[key].as_i64() {
            record[key] = id.into();
        }
    }
    if node["collapsed"] == true {
        record["collapsed"] = true.into();
    }
    Some(record)
}

/// Wire offsets are already UTF-16 code units. Preserve their original order.
pub fn serialize_message_entities(entities: &Value) -> Option<Vec<Value>> {
    let entities: Vec<_> = items(entities).iter().filter_map(entity).collect();
    (!entities.is_empty()).then_some(entities)
}

pub fn rich_message_of(message: &Value) -> Option<&Value> {
    let rich = &message["rich_message"];
    if nonempty(&message["raw_text"]).is_some() || nonempty(&message["message"]).is_some() {
        return None;
    }
    (kind(rich) == "RichMessage" && rich["blocks"].is_array()).then_some(rich)
}

fn wire_text(message: &Value) -> &str {
    ["raw_text", "message", "text"]
        .iter()
        .find_map(|&k| message[k].as_str())
        .unwrap_or_default()
}

pub fn message_plain_text(message: &Value) -> String {
    let raw = wire_text(message);
    if raw.is_empty()
        && let Some(rich) = rich_message_of(message)
    {
        return render_rich_message(rich).0;
    }
    raw.to_owned()
}

pub fn message_entities(message: &Value) -> Option<Vec<Value>> {
    serialize_message_entities(&message["entities"]).or_else(|| {
        let spans = render_rich_message(rich_message_of(message)?).1;
        (!spans.is_empty()).then_some(spans)
    })
}

pub(crate) fn message_content(message: &Value) -> (String, Vec<Value>) {
    let raw = wire_text(message);
    let entities = serialize_message_entities(&message["entities"]);
    if let Some(rich) = rich_message_of(message) {
        let (text, spans) = render_rich_message(rich);
        return (
            if raw.is_empty() { text } else { raw.to_owned() },
            entities.unwrap_or(spans),
        );
    }
    (raw.to_owned(), entities.unwrap_or_default())
}

fn inline_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "TextBold" => "bold",
        "TextItalic" => "italic",
        "TextUnderline" => "underline",
        "TextStrike" => "strikethrough",
        "TextFixed" => "code",
        "TextSpoiler" => "spoiler",
        "TextUrl" => "text_url",
        "TextEmail" | "TextAutoEmail" => "email",
        "TextPhone" | "TextAutoPhone" => "phone",
        "TextAutoUrl" => "url",
        "TextMention" => "mention",
        "TextMentionName" => "mention_name",
        "TextHashtag" => "hashtag",
        "TextCashtag" => "cashtag",
        "TextBotCommand" => "bot_command",
        "TextBankCard" => "bank_card",
        _ => return None,
    })
}

// The limit and offset must refer to the same UTF-16 coordinate space.
fn clip(span: &mut Value, limit: u64) -> bool {
    let available = limit.saturating_sub(span["offset"].as_u64().unwrap());
    let len = available.min(span["length"].as_u64().unwrap());
    span["length"] = len.into();
    len > 0
}

#[derive(Default)]
struct Renderer {
    text: String,
    units: u64,
    // Only newline fragments emitted on their own are excluded from spans.
    line_breaks: u64,
    entities: Vec<Value>,
}

impl Renderer {
    fn emit(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.units += text.encode_utf16().count() as u64;
        self.line_breaks = if text == "\n" {
            self.line_breaks + 1
        } else {
            0
        };
        self.text.push_str(text);
    }

    fn close(&mut self, start: u64, tag: &str, extras: &[(&str, Option<&Value>)]) {
        let end = self.units - self.line_breaks;
        if end <= start {
            return;
        }
        let mut span = json!({"type":tag,"offset":start,"length":end-start});
        for &(key, value) in extras {
            if let Some(v) = value {
                span[key] = v.clone();
            }
        }
        self.entities.push(span);
    }

    fn inline(&mut self, node: &Value) {
        if let Some(s) = node.as_str() {
            self.emit(s);
            return;
        }
        let start = self.units;
        let text = &node["text"];
        match kind(node) {
            "TextPlain" => self.emit(&text.as_str().unwrap_or_default().replace('\u{200b}', "")),
            "TextConcat" => {
                for child in items(&node["texts"]) {
                    self.inline(child);
                }
            }
            "TextEmpty" | "TextImage" => {}
            "TextCustomEmoji" => {
                self.emit(node["alt"].as_str().unwrap_or_default());
                self.close(
                    start,
                    "custom_emoji",
                    &[(
                        "document_id",
                        node.get("document_id").filter(|v| v.is_i64()),
                    )],
                );
            }
            "TextMath" => self.emit(node["source"].as_str().unwrap_or_default()),
            "TextWithEntities" => {
                self.emit(text.as_str().unwrap_or_default());
                for mut span in items(&node["entities"]).iter().filter_map(entity) {
                    if clip(&mut span, self.units - start) {
                        span["offset"] = (start + span["offset"].as_u64().unwrap()).into();
                        self.entities.push(span);
                    }
                }
            }
            name => {
                if text.is_object() || text.is_string() {
                    self.inline(text);
                }
                if let Some(tag) = inline_type(name) {
                    self.close(
                        start,
                        tag,
                        &[
                            ("url", node.get("url").filter(|v| nonempty(v).is_some())),
                            ("user_id", node.get("user_id").filter(|v| v.is_i64())),
                        ],
                    );
                }
            }
        }
    }

    fn line(&mut self, node: &Value, tag: Option<&str>) {
        let start = self.units;
        self.inline(node);
        if let Some(tag) = tag {
            self.close(start, tag, &[]);
        }
        if self.units > start {
            self.emit("\n");
        }
    }

    fn blocks(&mut self, blocks: &Value) {
        for block in items(blocks) {
            self.block(block);
        }
    }

    fn block(&mut self, block: &Value) {
        let text = &block["text"];
        let start = self.units;
        match kind(block) {
            "PageBlockParagraph" => {
                self.inline(text);
                self.emit("\n");
            }
            "PageBlockTitle" | "PageBlockSubtitle" | "PageBlockHeader" | "PageBlockSubheader"
            | "PageBlockKicker" | "PageBlockHeading1" | "PageBlockHeading2"
            | "PageBlockHeading3" | "PageBlockHeading4" | "PageBlockHeading5"
            | "PageBlockHeading6" => self.line(text, Some("bold")),
            "PageBlockDivider" => {
                self.emit("———");
                self.emit("\n");
            }
            "PageBlockBlockquote" | "PageBlockPullquote" => {
                self.line(text, Some("blockquote"));
                self.line(&block["caption"], None);
            }
            "PageBlockBlockquoteBlocks" => {
                self.blocks(&block["blocks"]);
                self.close(start, "blockquote", &[]);
                self.line(&block["caption"], None);
            }
            "PageBlockList" | "PageBlockOrderedList" => self.list(block),
            "PageBlockPreformatted" => {
                self.inline(text);
                self.close(
                    start,
                    "pre",
                    &[(
                        "language",
                        block.get("language").filter(|v| nonempty(v).is_some()),
                    )],
                );
                if self.units > start && !self.text.ends_with('\n') {
                    self.emit("\n");
                }
            }
            "PageBlockTable" => {
                self.line(&block["title"], Some("bold"));
                for row in items(&block["rows"]) {
                    for (i, cell) in items(&row["cells"]).iter().enumerate() {
                        if i > 0 {
                            self.emit(" | ");
                        }
                        let start = self.units;
                        self.inline(&cell["text"]);
                        if cell["header"] == true {
                            self.close(start, "bold", &[]);
                        }
                    }
                    self.emit("\n");
                }
            }
            "PageBlockDetails" => {
                self.line(&block["title"], Some("bold"));
                self.blocks(&block["blocks"]);
            }
            "PageBlockPhoto" | "PageBlockVideo" | "PageBlockAudio" | "PageBlockCollage"
            | "PageBlockSlideshow" | "PageBlockMap" | "PageBlockEmbed" | "PageBlockEmbedPost" => {
                let label = kind(block)
                    .trim_start_matches("PageBlock")
                    .replace("EmbedPost", "Post")
                    .to_ascii_lowercase();
                self.emit(&format!("[{label}]"));
                self.emit("\n");
                self.line(&block["caption"]["text"], None);
            }
            "PageBlockCover" => self.block(&block["cover"]),
            "PageBlockAuthorDate" => self.line(&block["author"], None),
            "PageBlockMath" => self.line(&block["source"], None),
            "PageBlockRelatedArticles" => self.line(&block["title"], None),
            _ if text.is_object() => self.line(text, None),
            _ => {}
        }
    }

    fn list(&mut self, block: &Value) {
        let first = block["start"].as_i64().unwrap_or(1);
        for (index, item) in items(&block["items"]).iter().enumerate() {
            if item["checkbox"] == true {
                self.emit(if item["checked"] == true {
                    "☑ "
                } else {
                    "☐ "
                });
            } else if kind(block) == "PageBlockOrderedList" {
                let label = nonempty(&item["num"])
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        item["value"]
                            .as_i64()
                            .unwrap_or_else(|| first.saturating_add(index as i64))
                            .to_string()
                    });
                self.emit(&format!("{label}. "));
            } else {
                self.emit("• ");
            }
            if matches!(
                kind(item),
                "PageListItemBlocks" | "PageListOrderedItemBlocks"
            ) {
                let start = self.units;
                self.blocks(&item["blocks"]);
                if self.units == start {
                    self.emit("\n");
                }
            } else {
                self.inline(&item["text"]);
                self.emit("\n");
            }
        }
    }

    fn finish(mut self) -> (String, Vec<Value>) {
        let end = self.text.trim_end_matches('\n').len();
        let limit = self.units - (self.text.len() - end) as u64;
        self.text.truncate(end);
        self.entities.retain_mut(|span| clip(span, limit));
        self.entities
            .sort_by_key(|e| (e["offset"].as_u64(), Reverse(e["length"].as_u64())));
        (self.text, self.entities)
    }
}

pub fn render_rich_message(rich: &Value) -> (String, Vec<Value>) {
    let mut renderer = Renderer::default();
    renderer.blocks(&rich["blocks"]);
    renderer.finish()
}

fn remove_access_hashes(value: &mut Value) {
    match value {
        Value::Object(obj) => {
            obj.remove("access_hash");
            obj.values_mut().for_each(remove_access_hashes);
        }
        Value::Array(array) => array.iter_mut().for_each(remove_access_hashes),
        _ => {}
    }
}

/// Retain the original blocks without session handles or media inventories.
pub fn rich_message_payload(rich: &Value) -> Value {
    let mut blocks: Vec<_> = items(&rich["blocks"])
        .iter()
        .filter(|b| b.is_object())
        .cloned()
        .collect();
    blocks.iter_mut().for_each(remove_access_hashes);
    let mut payload = json!({"blocks":blocks});
    for key in ["rtl", "part"] {
        if rich[key] == true {
            payload[key] = true.into();
        }
    }
    payload
}

pub fn message_rich_payload(message: &Value) -> Option<Value> {
    rich_message_of(message).map(rich_message_payload)
}
