// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use ta_telegram::tl::{Deserializable, Serializable};

fn plain(text: &str) -> e::RichText {
    t::TextPlain { text: text.into() }.into()
}

fn tree(blocks: Vec<e::PageBlock>) -> e::RichMessage {
    t::RichMessage {
        rtl: true,
        part: false,
        blocks,
        photos: vec![t::PhotoEmpty { id: 1 }.into()],
        documents: vec![t::DocumentEmpty { id: 2 }.into()],
    }
    .into()
}

fn caption(text: &str) -> e::PageCaption {
    t::PageCaption {
        text: plain(text),
        credit: t::TextItalic {
            text: plain("credit"),
        }
        .into(),
    }
    .into()
}

#[test]
fn history_and_live_keep_nested_formatting_and_use_only_current_diff_text() {
    let link = t::TextUrl {
        text: plain("go"),
        url: "https://example.invalid/go".into(),
        webpage_id: 7,
    };
    let button = t::TextButton {
        text: t::TextBold { text: link.into() }.into(),
        r#type: t::InlineButtonTypeCopy {
            copy_text: "copied".into(),
        }
        .into(),
        style: Some(
            t::RichButtonStyle {
                bg_primary: false,
                bg_danger: false,
                bg_success: true,
                link: true,
            }
            .into(),
        ),
    };
    let date = t::TextDate {
        date: 60,
        short_time: true,
        long_time: false,
        short_date: false,
        long_date: true,
        day_of_week: true,
        relative: false,
        text: t::TextDiff {
            text: button.into(),
            old_text: t::TextStrike { text: plain("old") }.into(),
        }
        .into(),
    };
    let paragraph = t::PageBlockParagraph {
        text: t::TextConcat {
            texts: vec![
                plain("🚲"),
                date.into(),
                t::TextMentionName {
                    text: plain("!"),
                    user_id: 5,
                }
                .into(),
            ],
        }
        .into(),
    };
    let rich_message = tree(vec![
        t::PageBlockBlockquoteBlocks {
            blocks: vec![paragraph.into()],
            caption: e::RichText::TextEmpty,
        }
        .into(),
    ]);

    // Same minimal bare Message shape as the capture fixtures, with no wire text.
    let mut bytes = vec![0; 8];
    bytes.extend(3_i32.to_bytes());
    bytes.extend(e::Peer::from(t::PeerUser { user_id: 5 }).to_bytes());
    bytes.extend(10_i32.to_bytes());
    bytes.extend(String::new().to_bytes());
    let mut message = t::Message::from_bytes(&bytes).unwrap();
    message.rich_message = Some(rich_message);
    let history = regular(&message, &Names::default()).unwrap();
    let live = crate::rich_message(message.rich_message.as_ref().unwrap());
    assert_eq!(history["rich_message"], live);
    let row = ta_messages::message_snapshot(&history);
    assert_eq!(row["text"], "🚲go!");
    assert_eq!(
        row["raw_data"]["entities"],
        json!([
            {"type":"blockquote","offset":0,"length":5},
            {"type":"text_url","offset":2,"length":2,"url":"https://example.invalid/go"},
            {"type":"bold","offset":2,"length":2},
            {"type":"mention_name","offset":4,"length":1,"user_id":5}
        ])
    );
    let raw = &row["raw_data"]["rich_message"];
    assert_eq!(raw["rtl"], true);
    for key in ["part", "photos", "documents"] {
        assert!(raw.get(key).is_none());
    }
    let date = &raw["blocks"][0]["blocks"][0]["text"]["texts"][1];
    assert_eq!(date["_"], "TextDate");
    assert_eq!(date["date"], "1970-01-01T00:01:00+00:00");
    assert_eq!(date["relative"], false);
    assert_eq!(date["short_time"], true);
    assert_eq!(date["long_time"], false);
    assert_eq!(date["short_date"], false);
    assert_eq!(date["long_date"], true);
    assert_eq!(date["day_of_week"], true);
    assert_eq!(date["text"]["old_text"]["_"], "TextStrike");
    let button = &date["text"]["text"];
    assert_eq!(button["_"], "TextButton");
    assert_eq!(
        button["type"],
        json!({"_":"InlineButtonTypeCopy","copy_text":"copied"})
    );
    assert_eq!(
        button["style"],
        json!({"_":"RichButtonStyle","link":true,
        "bg_primary":false,"bg_danger":false,"bg_success":true})
    );
    assert_eq!(button["text"]["text"]["webpage_id"], 7);

    message.message = "wire".into();
    let row = ta_messages::message_snapshot(&regular(&message, &Names::default()).unwrap());
    assert_eq!(row["text"], "wire");
    assert!(row["raw_data"].get("rich_message").is_none());
}

#[test]
fn embeds_and_related_articles_keep_metadata_but_render_only_labels_and_captions() {
    let embed = t::PageBlockEmbed {
        full_width: true,
        allow_scrolling: false,
        url: None,
        html: Some("<p>preview</p>".into()),
        poster_photo_id: Some(4),
        w: Some(50),
        h: Some(40),
        caption: caption("inner"),
    };
    let post = t::PageBlockEmbedPost {
        url: "https://example.invalid/post".into(),
        webpage_id: 8,
        author_photo_id: 9,
        author: "Writer".into(),
        date: 1,
        blocks: vec![embed.into()],
        caption: caption("outer"),
    };
    let articles = t::PageBlockRelatedArticles {
        title: t::TextItalic {
            text: plain("More"),
        }
        .into(),
        articles: vec![
            t::PageRelatedArticle {
                url: "https://example.invalid/a".into(),
                webpage_id: 10,
                title: Some("A".into()),
                description: Some("Summary".into()),
                photo_id: Some(11),
                author: Some("Author".into()),
                published_date: Some(2),
            }
            .into(),
            t::PageRelatedArticle {
                url: "https://example.invalid/b".into(),
                webpage_id: 12,
                title: None,
                description: None,
                photo_id: None,
                author: None,
                published_date: None,
            }
            .into(),
        ],
    };
    let value = rich(&tree(vec![post.into(), articles.into()]));
    let (text, entities) = ta_messages::render_rich_message(&value);
    assert_eq!(text, "[post]\nouter\nMore");
    assert_eq!(
        entities,
        vec![json!({"type":"italic","offset":13,"length":4})]
    );
    let payload = ta_messages::rich_message_payload(&value);
    let post = &payload["blocks"][0];
    assert_eq!(post["url"], "https://example.invalid/post");
    assert_eq!(post["webpage_id"], 8);
    assert_eq!(post["author_photo_id"], 9);
    assert_eq!(post["author"], "Writer");
    assert_eq!(post["date"], "1970-01-01T00:00:01+00:00");
    assert_eq!(
        post["blocks"][0],
        json!({
            "_":"PageBlockEmbed","full_width":true,"allow_scrolling":false,
            "url":null,"html":"<p>preview</p>","poster_photo_id":4,"w":50,"h":40,
            "caption":{"_":"PageCaption","text":{"_":"TextPlain","text":"inner"},
                "credit":{"_":"TextItalic","text":{"_":"TextPlain","text":"credit"}}}
        })
    );
    assert_eq!(
        payload["blocks"][1]["articles"],
        json!([
            {"_":"PageRelatedArticle","url":"https://example.invalid/a","webpage_id":10,
             "title":"A","description":"Summary","photo_id":11,"author":"Author",
             "published_date":"1970-01-01T00:00:02+00:00"},
            {"_":"PageRelatedArticle","url":"https://example.invalid/b","webpage_id":12,
             "title":null,"description":null,"photo_id":null,"author":null,"published_date":null}
        ])
    );
}

#[test]
fn button_rows_preserve_actions_and_base64_but_never_peer_handles() {
    let button = |action| {
        e::PageButton::from(t::PageButton {
            text: t::TextUnderline {
                text: plain("label"),
            }
            .into(),
            r#type: action,
            style: None,
        })
    };
    let row = t::PageBlockButtonRow {
        align_left: false,
        align_center: true,
        align_right: false,
        buttons: vec![
            button(
                t::InlineButtonTypeCallback {
                    requires_password: false,
                    data: vec![0, 1],
                }
                .into(),
            ),
            button(
                t::InputInlineButtonTypeUserProfile {
                    user_id: t::InputUserFromMessage {
                        user_id: 2,
                        msg_id: 3,
                        peer: t::InputPeerChannel {
                            channel_id: 4,
                            access_hash: 0,
                        }
                        .into(),
                    }
                    .into(),
                }
                .into(),
            ),
            button(
                t::InlineButtonTypeSwitchInline {
                    same_peer: true,
                    query: "find".into(),
                    peer_types: Some(vec![e::InlineQueryPeerType::Chat]),
                }
                .into(),
            ),
        ],
    };
    let value = rich(&tree(vec![row.into()]));
    assert_eq!(
        ta_messages::render_rich_message(&value),
        (String::new(), vec![])
    );
    let row = &value["blocks"][0];
    assert_eq!(row["align_center"], true);
    assert_eq!(row["align_left"], false);
    assert_eq!(row["align_right"], false);
    let buttons = &row["buttons"];
    assert_eq!(
        buttons[0],
        json!({"_":"PageButton","text":{"_":"TextUnderline",
        "text":{"_":"TextPlain","text":"label"}},"style":null,
        "type":{"_":"InlineButtonTypeCallback","requires_password":false,"data":"AAE="}})
    );
    assert_eq!(
        buttons[1]["type"]["user_id"],
        json!({"_":"InputUserFromMessage",
        "user_id":2,"msg_id":3,"peer":{"_":"InputPeerChannel","channel_id":4}})
    );
    assert_eq!(
        buttons[2]["type"]["peer_types"],
        json!([{"_":"InlineQueryPeerTypeChat"}])
    );
    assert!(!value.to_string().contains("access_hash"));
}

#[test]
fn channel_and_map_keep_public_fields_and_distinguish_empty_points() {
    let mut bytes = vec![0; 8];
    bytes.extend(1_i64.to_bytes());
    bytes.extend("Room".to_owned().to_bytes());
    bytes.extend(e::ChatPhoto::Empty.to_bytes());
    bytes.extend(5_i32.to_bytes());
    let mut channel = t::Channel::from_bytes(&bytes).unwrap();
    channel.access_hash = Some(0);
    channel.photo = t::ChatPhoto {
        has_video: false,
        photo_id: 2,
        stripped_thumb: Some(vec![255, 254, 253, 252]),
        dc_id: 1,
    }
    .into();
    let map = |geo| {
        e::PageBlock::from(t::PageBlockMap {
            geo,
            zoom: 1,
            w: 20,
            h: 30,
            caption: caption("map"),
        })
    };
    let value = rich(&tree(vec![
        t::PageBlockChannel {
            channel: channel.into(),
        }
        .into(),
        map(t::GeoPoint {
            long: 0.0,
            lat: 0.0,
            access_hash: 0,
            accuracy_radius: Some(2),
        }
        .into()),
        map(e::GeoPoint::Empty),
        t::PageBlockAuthorDate {
            author: plain("A"),
            published_date: 0,
        }
        .into(),
        t::InputPageBlockMap {
            geo: t::InputGeoPoint {
                lat: 1.0,
                long: 2.0,
                accuracy_radius: None,
            }
            .into(),
            zoom: 2,
            w: 20,
            h: 30,
            caption: caption("input"),
        }
        .into(),
        t::PageBlockChannel {
            channel: t::CommunityForbidden {
                id: 3,
                title: "Group".into(),
                access_hash: Some(0),
            }
            .into(),
        }
        .into(),
    ]));
    let blocks = &value["blocks"];
    let channel = &blocks[0]["channel"];
    assert_eq!(channel["_"], "Channel");
    assert_eq!(channel["date"], "1970-01-01T00:00:05+00:00");
    assert_eq!(channel["title"], "Room");
    assert_eq!(channel["photo"]["stripped_thumb"], "//79/A==");
    assert_eq!(
        blocks[1]["geo"],
        json!({"_":"GeoPoint","long":0.0,"lat":0.0,"accuracy_radius":2})
    );
    assert_eq!(blocks[2]["geo"], json!({"_":"GeoPointEmpty"}));
    assert_eq!(blocks[3].get("published_date"), Some(&Value::Null));
    assert_eq!(blocks[4]["_"], "InputPageBlockMap");
    assert_eq!(
        blocks[4]["geo"],
        json!({"_":"InputGeoPoint","lat":1.0,"long":2.0,"accuracy_radius":null})
    );
    assert_eq!(
        blocks[5]["channel"],
        json!({"_":"CommunityForbidden","id":3,"title":"Group"})
    );
    assert!(!value.to_string().contains("access_hash"));
}

#[test]
fn button_with_optional_bot_preserves_public_fields_only() {
    let render = |bot| {
        let action = t::InputInlineButtonTypeUrlAuth {
            request_write_access: false,
            fwd_text: None,
            url: "https://example.invalid/".into(),
            bot,
        };
        buttons::button("TextButton", &plain("open"), &action.into(), None)
    };
    let without = render(None);
    assert_eq!(without["type"].get("bot"), Some(&Value::Null));
    let with = render(Some(
        t::InputUser {
            user_id: 7,
            access_hash: 999,
        }
        .into(),
    ));
    assert_eq!(with["type"]["bot"], json!({"_":"InputUser","user_id":7}));
}

// 9.x stores a giveaway's end with isoformat() of Telethon's UTC datetime
// (message_utils.py:1683-1687).
#[test]
fn a_giveaway_ends_at_an_iso_utc_time() {
    let giveaway = e::MessageMedia::Giveaway(t::MessageMediaGiveaway {
        only_new_subscribers: false,
        winners_are_visible: false,
        channels: vec![1, 2],
        countries_iso2: None,
        prize_description: None,
        quantity: 3,
        months: Some(3),
        stars: None,
        until_date: 1_788_220_800,
    });
    assert_eq!(
        media(&giveaway)["until_date"],
        json!("2026-09-01T00:00:00+00:00")
    );
    assert_eq!(
        giveaway_until(1_788_220_800).as_deref(),
        Some("2026-09-01T00:00:00+00:00")
    );
}
