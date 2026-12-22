// SPDX-License-Identifier: GPL-3.0-or-later
//! Public TL fields in the input shape expected by ta-messages. As in
//! ta-listener, never serialize peer access hashes or file references.
use crate::mapping::{Names, marked, time};
use serde_json::{Value, json};
use ta_backup::Result;
use ta_telegram::tl::{self, enums as e, types as t};

mod buttons;
mod channel;
#[cfg(test)]
mod tests;

fn constructor(obj: &impl tl::Serializable) -> String {
    // Boxed TL constructors begin with a little-endian type ID. Read the
    // tag without allocating a second copy of the serialized payload.
    let mut id = None;
    obj.serialize(&mut |part| {
        if id.is_none() {
            id = part.try_into().ok().map(u32::from_le_bytes)
        }
    });
    let mut name = tl::name_for_id(id.unwrap_or_default()).to_owned();
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_uppercase()
    }
    name
}

fn entity(e: &e::MessageEntity) -> Value {
    use e::MessageEntity::*;
    let mut v = json!({"_":constructor(e),"offset":e.offset(),"length":e.length()});
    match e {
        Pre(a) => v["language"] = json!(a.language),
        TextUrl(a) => v["url"] = json!(a.url),
        MentionName(a) => v["user_id"] = a.user_id.into(),
        CustomEmoji(a) => v["document_id"] = a.document_id.into(),
        Blockquote(a) => v["collapsed"] = a.collapsed.into(),
        _ => {}
    }
    v
}

/// A giveaway's end as 9.x stores it: Telethon's UTC datetime through
/// isoformat() (message_utils.py:1683-1687), so `2026-09-01T00:00:00+00:00`.
pub fn giveaway_until(seconds: i32) -> Option<String> {
    time(seconds).ok().map(|d| d.and_utc().to_rfc3339())
}

// Telethon reads a zero TL date as None. Its other dates are UTC datetimes,
// which the Python rich-message payload stores with datetime.isoformat().
fn rich_date(seconds: i32) -> Option<String> {
    if seconds == 0 {
        return None;
    }
    time(seconds).ok().map(|d| d.and_utc().to_rfc3339())
}

// The two byte fields in rich blocks (button data and stripped thumbnails)
// are standard padded base64 in the archive. Keep the conversion local so
// ta-capture needs no additional dependencies.
fn rich_bytes(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(DIGITS[(a >> 2) as usize] as char);
        out.push(DIGITS[((a & 3) << 4 | b >> 4) as usize] as char);
        out.push(if chunk.len() > 1 {
            DIGITS[((b & 15) << 2 | c >> 6) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            DIGITS[(c & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

// Input references can be nested in buttons and migrated chats. Copy the
// public identifiers explicitly at every level, without peer credentials.
fn input_peer(peer: &e::InputPeer) -> Value {
    use e::InputPeer::*;
    match peer {
        Empty | PeerSelf => json!({"_":constructor(peer)}),
        Chat(p) => json!({"_":"InputPeerChat","chat_id":p.chat_id}),
        User(p) => json!({"_":"InputPeerUser","user_id":p.user_id}),
        Channel(p) => json!({"_":"InputPeerChannel","channel_id":p.channel_id}),
        UserFromMessage(p) => json!({"_":"InputPeerUserFromMessage",
            "user_id":p.user_id,"msg_id":p.msg_id,"peer":input_peer(&p.peer)}),
        ChannelFromMessage(p) => json!({"_":"InputPeerChannelFromMessage",
            "channel_id":p.channel_id,"msg_id":p.msg_id,"peer":input_peer(&p.peer)}),
    }
}

fn rich_text(t: &e::RichText) -> Value {
    use e::RichText::*;
    let mut v = json!({"_":constructor(t)});
    v["text"] = match t {
        TextPlain(a) => json!(a.text),
        TextBold(a) => rich_text(&a.text),
        TextItalic(a) => rich_text(&a.text),
        TextUnderline(a) => rich_text(&a.text),
        TextFixed(a) => rich_text(&a.text),
        TextStrike(a) => rich_text(&a.text),
        TextSpoiler(a) => rich_text(&a.text),
        TextUrl(a) => {
            v["url"] = json!(a.url);
            v["webpage_id"] = json!(a.webpage_id);
            rich_text(&a.text)
        }
        TextMentionName(a) => {
            v["user_id"] = a.user_id.into();
            rich_text(&a.text)
        }
        TextMention(a) => rich_text(&a.text),
        TextHashtag(a) => rich_text(&a.text),
        TextAutoUrl(a) => rich_text(&a.text),
        TextCustomEmoji(a) => {
            return json!({"_":"TextCustomEmoji","document_id":a.document_id,"alt":a.alt});
        }
        TextConcat(a) => {
            v["texts"] = a.texts.iter().map(rich_text).collect();
            return v;
        }
        TextEmpty => return v,
        TextMath(a) => return json!({"_":"TextMath","source":a.source}),
        TextImage(a) => return json!({"_":"TextImage","document_id":a.document_id,"w":a.w,"h":a.h}),
        TextSubscript(a) => rich_text(&a.text),
        TextSuperscript(a) => rich_text(&a.text),
        TextMarked(a) => rich_text(&a.text),
        TextBotCommand(a) => rich_text(&a.text),
        TextCashtag(a) => rich_text(&a.text),
        TextAutoEmail(a) => rich_text(&a.text),
        TextAutoPhone(a) => rich_text(&a.text),
        TextBankCard(a) => rich_text(&a.text),
        TextTonAddress(a) => rich_text(&a.text),
        TextEmail(a) => {
            v["email"] = json!(a.email);
            rich_text(&a.text)
        }
        TextPhone(a) => {
            v["phone"] = json!(a.phone);
            rich_text(&a.text)
        }
        TextAnchor(a) => {
            v["name"] = json!(a.name);
            rich_text(&a.text)
        }
        TextDate(a) => {
            v["date"] = rich_date(a.date).into();
            v["relative"] = a.relative.into();
            v["short_time"] = a.short_time.into();
            v["long_time"] = a.long_time.into();
            v["short_date"] = a.short_date.into();
            v["long_date"] = a.long_date.into();
            v["day_of_week"] = a.day_of_week.into();
            rich_text(&a.text)
        }
        TextDiff(a) => {
            v["old_text"] = rich_text(&a.old_text);
            rich_text(&a.text)
        }
        TextButton(a) => {
            return buttons::button("TextButton", &a.text, &a.r#type, a.style.as_ref());
        }
    };
    v
}

fn caption(e::PageCaption::Caption(c): &e::PageCaption) -> Value {
    json!({"_":"PageCaption","text":rich_text(&c.text),"credit":rich_text(&c.credit)})
}

fn blocks(items: &[e::PageBlock]) -> Value {
    items.iter().map(block).collect()
}

fn list_item(item: &e::PageListItem) -> Value {
    let mut row =
        json!({"_":constructor(item),"checkbox":item.checkbox(),"checked":item.checked()});
    match item {
        e::PageListItem::Text(t) => row["text"] = rich_text(&t.text),
        e::PageListItem::Blocks(t) => row["blocks"] = blocks(&t.blocks),
    }
    row
}

fn ordered_item(item: &e::PageListOrderedItem) -> Value {
    let (num, value, kind, key, content) = match item {
        e::PageListOrderedItem::Text(t) => (&t.num, t.value, &t.r#type, "text", rich_text(&t.text)),
        e::PageListOrderedItem::Blocks(t) => {
            (&t.num, t.value, &t.r#type, "blocks", blocks(&t.blocks))
        }
    };
    json!({"_":constructor(item),"checkbox":item.checkbox(),"checked":item.checked(),
        "num":num,"value":value,"type":kind,(key):content})
}

fn table_row(e::PageTableRow::Row(r): &e::PageTableRow) -> Value {
    let cells:Value=r.cells.iter().map(|e::PageTableCell::Cell(c)|{
        json!({"_":"PageTableCell","text":c.text.as_ref().map(rich_text),"header":c.header,
            "colspan":c.colspan,"rowspan":c.rowspan,"align_center":c.align_center,
            "align_right":c.align_right,"valign_middle":c.valign_middle,"valign_bottom":c.valign_bottom})
    }).collect();
    json!({"_":"PageTableRow","cells":cells})
}

fn article(e::PageRelatedArticle::Article(a): &e::PageRelatedArticle) -> Value {
    json!({"_":"PageRelatedArticle","url":a.url,"webpage_id":a.webpage_id,
        "title":a.title,"description":a.description,"photo_id":a.photo_id,
        "author":a.author,"published_date":a.published_date.and_then(rich_date)})
}

fn block(b: &e::PageBlock) -> Value {
    use e::PageBlock::*;
    let mut result = json!({"_":constructor(b)});
    match b {
        Unsupported | Divider => {}
        Paragraph(v) => result["text"] = rich_text(&v.text),
        Title(v) => result["text"] = rich_text(&v.text),
        Subtitle(v) => result["text"] = rich_text(&v.text),
        Header(v) => result["text"] = rich_text(&v.text),
        Subheader(v) => result["text"] = rich_text(&v.text),
        Footer(v) => result["text"] = rich_text(&v.text),
        Heading1(v) => result["text"] = rich_text(&v.text),
        Heading2(v) => result["text"] = rich_text(&v.text),
        Heading3(v) => result["text"] = rich_text(&v.text),
        Heading4(v) => result["text"] = rich_text(&v.text),
        Heading5(v) => result["text"] = rich_text(&v.text),
        Heading6(v) => result["text"] = rich_text(&v.text),
        Kicker(v) => result["text"] = rich_text(&v.text),
        Thinking(v) => result["text"] = rich_text(&v.text),
        Blockquote(v) => {
            result["collapsed"] = v.collapsed.into();
            result["caption"] = rich_text(&v.caption);
            result["text"] = rich_text(&v.text)
        }
        Pullquote(v) => {
            result["caption"] = rich_text(&v.caption);
            result["text"] = rich_text(&v.text)
        }
        Preformatted(v) => {
            result["language"] = json!(v.language);
            result["text"] = rich_text(&v.text)
        }
        AuthorDate(v) => {
            result["author"] = rich_text(&v.author);
            result["published_date"] = rich_date(v.published_date).into()
        }
        Anchor(v) => result["name"] = json!(v.name),
        Math(v) => result["source"] = json!(v.source),
        Cover(v) => result["cover"] = block(&v.cover),
        BlockquoteBlocks(v) => {
            result["blocks"] = blocks(&v.blocks);
            result["caption"] = rich_text(&v.caption)
        }
        Details(v) => {
            result["blocks"] = blocks(&v.blocks);
            result["open"] = v.open.into();
            result["title"] = rich_text(&v.title)
        }
        RelatedArticles(v) => {
            result["title"] = rich_text(&v.title);
            result["articles"] = v.articles.iter().map(article).collect();
        }
        ButtonRow(v) => {
            result["align_left"] = v.align_left.into();
            result["align_center"] = v.align_center.into();
            result["align_right"] = v.align_right.into();
            result["buttons"] = v.buttons.iter().map(buttons::page_button).collect();
        }
        Channel(v) => result["channel"] = channel::chat(&v.channel),
        List(v) => result["items"] = v.items.iter().map(list_item).collect(),
        OrderedList(v) => {
            result["start"] = v.start.into();
            result["type"] = json!(v.r#type);
            result["reversed"] = v.reversed.into();
            result["items"] = v.items.iter().map(ordered_item).collect();
        }
        Table(v) => {
            result["title"] = rich_text(&v.title);
            result["bordered"] = v.bordered.into();
            result["striped"] = v.striped.into();
            result["compact"] = v.compact.into();
            result["rows"] = v.rows.iter().map(table_row).collect();
        }
        Photo(v) => {
            result["photo_id"] = v.photo_id.into();
            result["spoiler"] = v.spoiler.into();
            result["caption"] = caption(&v.caption);
            result["url"] = json!(v.url);
            result["webpage_id"] = v.webpage_id.into()
        }
        Video(v) => {
            result["video_id"] = v.video_id.into();
            result["spoiler"] = v.spoiler.into();
            result["caption"] = caption(&v.caption);
            result["autoplay"] = v.autoplay.into();
            result["loop"] = v.r#loop.into()
        }
        Audio(v) => {
            result["audio_id"] = v.audio_id.into();
            result["caption"] = caption(&v.caption)
        }
        Document(v) => {
            result["document_id"] = v.document_id.into();
            result["caption"] = caption(&v.caption)
        }
        Embed(v) => {
            result["full_width"] = v.full_width.into();
            result["allow_scrolling"] = v.allow_scrolling.into();
            result["url"] = json!(v.url);
            result["html"] = json!(v.html);
            result["poster_photo_id"] = v.poster_photo_id.into();
            result["w"] = v.w.into();
            result["h"] = v.h.into();
            result["caption"] = caption(&v.caption)
        }
        EmbedPost(v) => {
            result["url"] = json!(v.url);
            result["webpage_id"] = v.webpage_id.into();
            result["author_photo_id"] = v.author_photo_id.into();
            result["author"] = json!(v.author);
            result["date"] = rich_date(v.date).into();
            result["blocks"] = blocks(&v.blocks);
            result["caption"] = caption(&v.caption)
        }
        Map(v) => {
            result["geo"] = match &v.geo {
                e::GeoPoint::Empty => json!({"_":"GeoPointEmpty"}),
                e::GeoPoint::Point(p) => json!({"_":"GeoPoint","lat":p.lat,
                    "long":p.long,"accuracy_radius":p.accuracy_radius}),
            };
            result["caption"] = caption(&v.caption);
            result["zoom"] = v.zoom.into();
            result["w"] = v.w.into();
            result["h"] = v.h.into();
        }
        InputPageBlockMap(v) => {
            result["geo"] = match &v.geo {
                e::InputGeoPoint::Empty => json!({"_":"InputGeoPointEmpty"}),
                e::InputGeoPoint::Point(p) => json!({"_":"InputGeoPoint","lat":p.lat,
                    "long":p.long,"accuracy_radius":p.accuracy_radius}),
            };
            result["caption"] = caption(&v.caption);
            result["zoom"] = v.zoom.into();
            result["w"] = v.w.into();
            result["h"] = v.h.into();
        }
        Slideshow(v) => {
            result["items"] = blocks(&v.items);
            result["caption"] = caption(&v.caption)
        }
        Collage(v) => {
            result["items"] = blocks(&v.items);
            result["caption"] = caption(&v.caption)
        }
    }
    result
}

pub fn rich(e::RichMessage::Message(r): &e::RichMessage) -> Value {
    let mut value = json!({"_":"RichMessage","part":r.part,"rtl":r.rtl});
    value["blocks"] = blocks(&r.blocks);
    value
}

fn label(e::TextWithEntities::Entities(t): &e::TextWithEntities) -> &str {
    &t.text
}
fn poll(e::Poll::Poll(p): &e::Poll, e::PollResults::Results(r): &e::PollResults) -> Value {
    let poll = {
        let answers = p
            .answers
            .iter()
            .filter_map(|a| {
                let e::PollAnswer::Answer(a) = a else {
                    return None;
                };
                Some(json!({"text":label(&a.text),"option":a.option}))
            })
            .collect::<Vec<_>>();
        json!({"id":p.id,"answers":answers,"question":label(&p.question),"closed":p.closed,
            "public_voters":p.public_voters,"multiple_choice":p.multiple_choice,"quiz":p.quiz})
    };
    let results=r.results.iter().flatten().map(|e::PollAnswerVoters::Voters(a)|
        json!({"option":a.option,"voters":a.voters,"correct":a.correct})).collect::<Vec<_>>();
    json!({"_":"MessageMediaPoll","poll":poll,"results":{"total_voters":r.total_voters,"results":results}})
}

fn geo(point: &e::GeoPoint) -> Value {
    match point {
        e::GeoPoint::Point(g) => {
            json!({"lat":g.lat,"long":g.long,"accuracy_radius":g.accuracy_radius})
        }
        _ => Value::Null,
    }
}
fn media(m: &e::MessageMedia) -> Value {
    use e::MessageMedia::*;
    match m {
        Poll(v) => poll(&v.poll, &v.results),
        WebPage(v) => {
            let e::WebPage::Page(p) = &v.webpage else {
                return Value::Null;
            };
            json!({"_":"MessageMediaWebPage","webpage":{"_":"WebPage","url":p.url,"display_url":p.display_url,
                "site_name":p.site_name,"title":p.title,"description":p.description}})
        }
        Geo(v) => json!({"_":"MessageMediaGeo","geo":geo(&v.geo)}),
        GeoLive(v) => {
            json!({"_":"MessageMediaGeoLive","geo":geo(&v.geo),"period":v.period,"heading":v.heading})
        }
        Venue(v) => {
            json!({"_":"MessageMediaVenue","geo":geo(&v.geo),"title":v.title,"address":v.address,"provider":v.provider,"venue_id":v.venue_id,"venue_type":v.venue_type})
        }
        Contact(v) => {
            json!({"_":"MessageMediaContact","user_id":v.user_id,"first_name":v.first_name,"last_name":v.last_name,"phone_number":v.phone_number,"vcard":v.vcard})
        }
        Dice(v) => json!({"_":"MessageMediaDice","emoticon":v.emoticon,"value":v.value}),
        Story(v) => json!({"_":"MessageMediaStory","id":v.id,"peer":marked(&v.peer).ok()}),
        Invoice(v) => {
            json!({"_":"MessageMediaInvoice","title":v.title,"description":v.description,"test":v.test,"currency":v.currency,"total_amount":v.total_amount})
        }
        Game(v) => {
            let e::Game::Game(g) = &v.game;
            json!({"_":"MessageMediaGame","game":{"title":g.title,"description":g.description,"short_name":g.short_name}})
        }
        Giveaway(v) => {
            json!({"_":"MessageMediaGiveaway","quantity":v.quantity,"months":v.months,"channels":v.channels,"until_date":giveaway_until(v.until_date)})
        }
        GiveawayResults(v) => {
            json!({"_":"MessageMediaGiveawayResults","winners_count":v.winners_count,"months":v.months})
        }
        Unsupported => json!({"_":"MessageMediaUnsupported"}),
        _ => Value::Null,
    }
}

pub fn regular(m: &t::Message, names: &Names) -> Result<Value> {
    let mut input = json!({"message":m.message,"edit_hide":m.edit_hide,"pinned":m.pinned,
        "post_author":m.post_author,"grouped_id":m.grouped_id,
        "media":m.media.as_ref().map(media)});
    input["rich_message"] = m.rich_message.as_ref().map(rich).into();
    input["entities"] = m.entities.iter().flatten().map(entity).collect();
    if let Some(e::MessageFwdHeader::Header(f)) = &m.fwd_from {
        let from = f.from_id.as_ref().map(marked).transpose()?;
        let name = f
            .from_name
            .as_ref()
            .filter(|s| !s.is_empty())
            .or_else(|| from.and_then(|id| names.get(&id)));
        input["fwd_from"] = json!({"from_id":from,"from_name":name,"channel_post":f.channel_post,
            "saved_from_peer":f.saved_from_peer.as_ref().map(marked).transpose()?,"saved_from_msg_id":f.saved_from_msg_id});
    }
    Ok(input)
}

/// The parts of a service action that an archive row keeps. The backup and the
/// listener share it, so both store the same.
pub fn service_action(action: &e::MessageAction) -> Value {
    use e::MessageAction::*;
    let mut a = json!({"_":constructor(action)});
    match action {
        ChatCreate(v) => a["title"] = json!(v.title),
        ChatEditTitle(v) => a["title"] = json!(v.title),
        ChannelCreate(v) => a["title"] = json!(v.title),
        TopicCreate(v) => a["title"] = json!(v.title),
        TopicEdit(v) => a["title"] = json!(v.title),
        ChatMigrateTo(v) => a["channel_id"] = v.channel_id.into(),
        ChannelMigrateFrom(v) => {
            a["title"] = json!(v.title);
            a["chat_id"] = v.chat_id.into()
        }
        ChatAddUser(v) => a["users"] = json!(v.users),
        ChatDeleteUser(v) => a["user_id"] = v.user_id.into(),
        _ => {}
    }
    a
}

pub fn service(action: &e::MessageAction, names: &Names) -> Value {
    let subject = match action {
        e::MessageAction::ChatAddUser(v) => v.users.first(),
        e::MessageAction::ChatDeleteUser(v) => Some(&v.user_id),
        _ => None,
    };
    json!({"action":service_action(action),"affected_name":subject.and_then(|id|names.get(id))})
}
