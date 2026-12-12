//! Mirror test_rich_message and test_entity_formatting with synthetic TL trees.
use serde_json::{Value, json};
use ta_messages::*;

fn render(blocks: Value) -> (String, Value) {
    let (text, entities) = render_rich_message(&json!({"_":"RichMessage","blocks":blocks}));
    (text, entities.into())
}

#[test]
fn wire_spans_only_keep_valid_ranges_and_typed_extras() {
    let wire = json!([
        {"_":"MessageEntityTextUrl","offset":5,"length":3,"url":"https://example.com"},
        {"_":"MessageEntityPre","offset":12,"length":5,"language":"py"},
        {"_":"MessageEntityBlockquote","offset":18,"length":4,"collapsed":true},
        {"_":"MessageEntityMentionName","offset":23,"length":2,"user_id":4},
        {"_":"MessageEntityCustomEmoji","offset":26,"length":2,"document_id":9},
        {"_":"MessageEntitySpoiler","offset":0,"length":4,"url":"","collapsed":false},
        {"_":"MessageEntityStrike","offset":3,"length":2},
        {"_":"MessageEntityBold","offset":-1,"length":4},
        {"_":"MessageEntityBold","offset":0,"length":0},
        {"_":"Unknown","offset":0,"length":2}
    ]);
    assert_eq!(
        json!(serialize_message_entities(&wire)),
        json!([
            {"type":"text_url","offset":5,"length":3,"url":"https://example.com"},
            {"type":"pre","offset":12,"length":5,"language":"py"},
            {"type":"blockquote","offset":18,"length":4,"collapsed":true},
            {"type":"mention_name","offset":23,"length":2,"user_id":4},
            {"type":"custom_emoji","offset":26,"length":2,"document_id":9},
            {"type":"spoiler","offset":0,"length":4},
            {"type":"strikethrough","offset":3,"length":2}
        ])
    );
    assert_eq!(serialize_message_entities(&json!([])), None);
}

#[test]
fn rendered_lines_and_stable_nested_span_order() {
    let (text, spans) = render(json!([
        {"_":"PageBlockHeading3","text":{"_":"TextPlain","text":"Plan"}},
        {"_":"PageBlockParagraph","text":{"_":"TextConcat","texts":[
            "Hello ",{"_":"TextBold","text":{"_":"TextItalic","text":"world"}},", see ",
            {"_":"TextUrl","text":"docs","url":"https://example.com/x"}]}},
        {"_":"PageBlockDivider"},{"_":"PageBlockBlockquote","text":"quoted","caption":{"_":"TextEmpty"}},
        {"_":"PageBlockPreformatted","text":"print('x')","language":"python"}
    ]));
    assert_eq!(text, "Plan\nHello world, see docs\n———\nquoted\nprint('x')");
    assert_eq!(
        spans,
        json!([
            {"type":"bold","offset":0,"length":4},
            {"type":"italic","offset":11,"length":5},
            {"type":"bold","offset":11,"length":5},
            {"type":"text_url","offset":22,"length":4,"url":"https://example.com/x"},
            {"type":"blockquote","offset":31,"length":6},
            {"type":"pre","offset":38,"length":10,"language":"python"}
        ])
    );
}

#[test]
fn utf16_rebasing_clipping_and_outer_spans() {
    let (text, spans) = render(
        json!([{"_":"PageBlockParagraph","text":{"_":"TextConcat","texts":[
            "🚀 ",{"_":"TextBold","text":{"_":"TextConcat","texts":[{"_":"TextFixed","text":"go"},"!"]}},
            {"_":"TextStrike","text":"gone"},{"_":"TextMentionName","text":"Test","user_id":4},
            {"_":"TextCustomEmoji","alt":"😀","document_id":9},
            {"_":"TextWithEntities","text":"w😀e","entities":[{"_":"MessageEntityBold","offset":0,"length":7},
                {"_":"MessageEntityItalic","offset":4,"length":1}]},"tail",
            {"_":"TextWithEntities","text":"end\n","entities":[{"_":"MessageEntityItalic","offset":0,"length":4}]}
        ]}}]),
    );
    assert_eq!(text, "🚀 go!goneTest😀w😀etailend");
    assert_eq!(
        spans,
        json!([
            {"type":"bold","offset":3,"length":3},{"type":"code","offset":3,"length":2},
            {"type":"strikethrough","offset":6,"length":4},{"type":"mention_name","offset":10,"length":4,"user_id":4},
            {"type":"custom_emoji","offset":14,"length":2,"document_id":9},{"type":"bold","offset":16,"length":4},
            {"type":"italic","offset":24,"length":3}
        ])
    );
}

#[test]
fn blank_paragraphs_lists_and_nested_items() {
    let (text, spans) = render(json!([
        {"_":"PageBlockParagraph","text":"a"},{"_":"PageBlockParagraph","text":{"_":"TextPlain","text":"\u{200b}"}},
        {"_":"PageBlockParagraph","text":{"_":"TextEmpty"}},
        {"_":"PageBlockList","items":[{"text":"one"},{"text":"done","checkbox":true,"checked":true},
            {"text":"todo","checkbox":true},{"_":"PageListItemBlocks","blocks":[{"_":"PageBlockParagraph","text":"nested"}]}]},
        {"_":"PageBlockOrderedList","start":3,"items":[{"num":"A","text":"first"},{"text":"second"},{"value":8,"text":"last"}]}
    ]));
    assert_eq!(
        text,
        "a\n\n\n• one\n☑ done\n☐ todo\n• nested\nA. first\n4. second\n8. last"
    );
    assert_eq!(spans, json!([]));
}

#[test]
fn tables_quotes_details_and_media() {
    let (text, spans) = render(json!([
        {"_":"PageBlockTable","title":"Totals","rows":[{"cells":[{"header":true,"text":"k"},{"text":"v"}]}]},
        {"_":"PageBlockDetails","title":"More","blocks":[{"_":"PageBlockParagraph","text":"inside"}]},
        {"_":"PageBlockPhoto","caption":{"text":"a caption"}},
        {"_":"PageBlockBlockquoteBlocks","blocks":[{"_":"PageBlockParagraph","text":"q1"},{"_":"PageBlockParagraph","text":"q2"}]}
    ]));
    assert_eq!(
        text,
        "Totals\nk | v\nMore\ninside\n[photo]\na caption\nq1\nq2"
    );
    assert_eq!(
        spans,
        json!([
            {"type":"bold","offset":0,"length":6},{"type":"bold","offset":7,"length":1},
            {"type":"bold","offset":13,"length":4},{"type":"blockquote","offset":text.find("q1").unwrap(),"length":5}
        ])
    );
}

#[test]
fn uncommon_nodes_keep_their_words() {
    let (text, spans) = render(json!([
        {"_":"PageBlockCover","cover":{"_":"PageBlockParagraph","text":"cover"}},
        {"_":"PageBlockAuthorDate","author":"Test"},{"_":"PageBlockMath","source":"x^2"},
        {"_":"PageBlockRelatedArticles","title":"related"},{"_":"PageBlockFooter","text":{"_":"TextPlain","text":"footer"}},
        {"_":"PageBlockParagraph","text":{"_":"TextConcat","texts":[{"_":"TextAnchor","text":"anchored"},
            {"_":"TextMarked","text":"!"},{"_":"TextMath","source":"y"},"raw"]}},
        {"_":"PageBlockUnsupported"},{"_":"PageBlockChannel"},{"_":"PageBlockList","items":[{"_":"PageListItemBlocks","blocks":[]}]}
    ]));
    assert_eq!(text, "cover\nTest\nx^2\nrelated\nfooter\nanchored!yraw\n• ");
    assert_eq!(spans, json!([]));
}

#[test]
fn wire_text_wins_and_partial_tree_excludes_handles_at_every_level() {
    let mut message = json!({"message":"","rich_message":{"_":"RichMessage","rtl":true,"part":true,
        "photos":[{}],"documents":[{}],"blocks":[{"_":"PageBlockTitle","text":"Title"},
        {"_":"PageBlockChannel","channel":{"children":[{"access_hash":1,"label":"x"}]}}]}});
    assert_eq!(message_plain_text(&message), "Title");
    assert_eq!(
        json!(message_entities(&message)),
        json!([{"type":"bold","offset":0,"length":5}])
    );
    let row = message_snapshot(&message);
    assert_eq!(row["text_may_be_truncated"], true);
    assert_eq!(
        row["raw_data"]["rich_message"],
        json!({"rtl":true,"part":true,"blocks":[
        {"_":"PageBlockTitle","text":"Title"},{"_":"PageBlockChannel","channel":{"children":[{"label":"x"}]}}]})
    );
    message["message"] = "wire".into();
    assert_eq!(message_plain_text(&message), "wire");
    assert_eq!(message_entities(&message), None);
    assert_eq!(message_rich_payload(&message), None);
}

#[test]
fn body_and_entities_always_come_from_the_same_source() {
    let mut message = json!({"text":"x","rich_message":{"_":"RichMessage","blocks":[
        {"_":"PageBlockTitle","text":"Title"}]}});
    let check = |message: &Value, text: &str, spans: Value| {
        let row = message_snapshot(message);
        assert_eq!(message_plain_text(message), text);
        assert_eq!(row["text"], text);
        assert_eq!(json!(message_entities(message).unwrap_or_default()), spans);
        assert_eq!(row["raw_data"]["entities"], spans);
    };
    check(&message, "x", json!([]));
    assert_eq!(message_entities(&message), None);
    message["entities"] = json!([{"_":"MessageEntityItalic","offset":0,"length":1}]);
    check(
        &message,
        "x",
        json!([{"type":"italic","offset":0,"length":1}]),
    );
    message["message"] = "".into();
    check(
        &message,
        "Title",
        json!([{"type":"bold","offset":0,"length":5}]),
    );
}
