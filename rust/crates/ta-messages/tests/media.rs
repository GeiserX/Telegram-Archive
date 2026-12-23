//! Synthetic cases from test_sticker_classification, test_round_video_classification,
//! test_media_metadata_persistence, test_media_versions and test_webpage_preview_photo.
use serde_json::{Value, json};
use ta_messages::*;

fn document(attrs: Value) -> Value {
    json!({"_":"MessageMediaDocument","document":{"id":5,"size":90000,"mime_type":"video/mp4","attributes":attrs}})
}

#[test]
fn sticker_precedence_and_video_audio_flags() {
    let video = json!({"_":"DocumentAttributeVideo"});
    let sticker = json!({"_":"DocumentAttributeSticker"});
    let decorated = json!({"_":"DocumentAttributeHasStickers"});
    let animated = json!({"_":"DocumentAttributeAnimated"});
    let round = json!({"_":"DocumentAttributeVideo","round_message":true});
    for (attrs, expected) in [
        (
            json!([video,{"_":"DocumentAttributeFilename"},sticker]),
            "sticker",
        ),
        (json!([sticker, video]), "sticker"),
        (json!([decorated, video]), "video"),
        (json!([decorated]), "document"),
        (json!([]), "document"),
        (json!([decorated, animated, video]), "animation"),
        (json!([video, animated]), "animation"),
        (json!([round, animated]), "video_note"),
        (json!([video, animated, sticker]), "sticker"),
        (json!([animated]), "animation"),
        (json!([animated, round]), "video_note"),
        (
            json!([{"_":"DocumentAttributeVideo","round_message":1}]),
            "video",
        ),
        (
            json!([{"_":"DocumentAttributeAudio","voice":true}]),
            "voice",
        ),
        (json!([{"_":"DocumentAttributeAudio"}]), "audio"),
    ] {
        assert_eq!(classify_media_type(&document(attrs)), Some(expected));
    }
    for doc in [Value::Null, json!({"_":"DocumentEmpty"})] {
        assert_eq!(
            classify_media_type(&json!({"_":"MessageMediaDocument","document":doc})),
            None
        );
    }
    assert_eq!(
        classify_media_type(&json!({"_":"MessageMediaPhoto"})),
        Some("photo")
    );
    assert_eq!(classify_media_type(&json!({})), None);
}

#[test]
fn metadata_contract_and_bankers_rounding() {
    for (duration, expected) in [(12.4, 12), (12.6, 13), (12.5, 12), (13.5, 14)] {
        let media = document(json!([{"duration":duration,"w":320,"h":200}]));
        assert_eq!(
            extract_media_attributes(&media),
            json!({"file_size":90000,"mime_type":"video/mp4",
            "width":320,"height":200,"duration":expected})
        );
        assert_eq!(declared_document_size(&json!({"media":media})), Some(90000));
    }
    assert_eq!(
        extract_media_attributes(&json!({"photo":{"sizes":[]}})),
        json!({"file_size":null,"mime_type":null,"width":null,"height":null,"duration":null})
    );
}

#[test]
fn largest_progressive_photo_and_animated_exception() {
    let mut media = json!({"_":"MessageMediaPhoto","photo":{"id":4,"sizes":[
        {"w":320,"h":240,"size":8000},{"w":1280,"h":960,"sizes":[1000,90000,20000,true]}]}});
    assert_eq!(
        extract_media_attributes(&media),
        json!({"file_size":90000,"mime_type":null,"width":1280,"height":960,"duration":null})
    );
    assert_eq!(declared_document_size(&json!({"media":media})), Some(90000));
    media["photo"]["video_sizes"] = json!([{}]);
    assert_eq!(declared_document_size(&json!({"media":media})), None);
    media["photo"]["sizes"][0]["size"] = 100000.into();
    assert_eq!(extract_media_attributes(&media)["width"], 320);
    assert_eq!(media_file_id(&media).unwrap(), "4");
}

#[test]
fn preview_card_and_download_are_independent() {
    let mut m = json!({"_":"MessageMediaWebPage","webpage":{"_":"WebPage","title":"Demo","description":"",
        "site_name":9,"url":"https://youtu.be/demo","photo":null}});
    assert_eq!(classify_media_type(&m), None);
    assert_eq!(
        extract_webpage_preview(&m),
        Some(json!({"title":"Demo","url":"https://youtu.be/demo"}))
    );
    m["webpage"]["document"] = document(json!([]))["document"].clone();
    assert_eq!(classify_media_type(&m), Some("webpage"));
    assert_eq!(media_file_id(&m).unwrap(), "5");
    assert_eq!(extract_media_attributes(&m)["file_size"], 90000);
    assert!(is_youtube_preview_video(&m));
    m["webpage"]["photo"] = json!({"id":4,"sizes":[{"size":17}]});
    assert_eq!(media_file_id(&m).unwrap(), "5");
    assert_eq!(declared_document_size(&json!({"media":m})), Some(90000));
    assert_eq!(extract_media_attributes(&m)["file_size"], 90000);
    m["webpage"]["document"] = Value::Null;
    assert!(!is_youtube_preview_video(&m));
    assert_eq!(media_file_id(&m).unwrap(), "4");
    m["webpage"]["_"] = "WebPagePending".into();
    assert_eq!(classify_media_type(&m), None);
    assert_eq!(extract_webpage_preview(&m), None);
    assert_eq!(media_file_id(&m), None);
}

#[test]
fn youtube_requires_whole_host_labels() {
    for s in [
        "youtube.com/watch",
        "https://Music.YouTube.com./a",
        "//youtu.be/a",
        "https://www.youtube-nocookie.com/embed/a",
        "youtubekids.com",
    ] {
        assert!(is_youtube_url(s), "{s}");
    }
    for s in [
        "notyoutube.com",
        "https://youtube.com.example.com",
        "https://example.com/?next=https://youtu.be",
        "http://[oops",
        "",
    ] {
        assert!(!is_youtube_url(s), "{s}");
    }
}

#[test]
fn download_policy_exempts_every_metadata_kind() {
    let cfg = json!({"download_media_types":["document"],"download_document_mime_types":["application/pdf"]});
    for kind in METADATA_ONLY_MEDIA_TYPES {
        assert!(media_download_allowed(&cfg, &Value::Null, Some(kind)));
    }
    let mut media = document(json!([{"file_name":"demo.PDF"}]));
    assert!(!media_download_allowed(&cfg, &media, Some("video")));
    assert!(media_download_allowed(&cfg, &media, Some("document")));
    media["document"]["attributes"] = json!([]);
    assert!(!media_download_allowed(&cfg, &media, Some("document")));
    media["document"]["mime_type"] = "Application/PDF; charset=utf-8".into();
    assert!(media_download_allowed(&cfg, &media, Some("document")));
}

#[test]
fn file_identity_and_display_have_different_prefix_rules() {
    assert_eq!(
        stored_media_file_id(Some("9"), Some("123456789012345.jpg")),
        Some("9")
    );
    assert_eq!(
        stored_media_file_id(None, Some("-111111111111111_x")),
        Some("-111111111111111")
    );
    for old in [
        "20240101123045_scan.pdf",
        "import_1_2_x",
        "123456789012345678901.jpg",
        "9_photo.jpg",
    ] {
        assert_eq!(stored_media_file_id(None, Some(old)), None);
    }
    for (stored, display) in [
        ("77_2026_x", "2026_x"),
        ("import_-1_2_x", "x"),
        ("１２_x", "１２_x"),
        ("1_", "1_"),
    ] {
        assert_eq!(media_display_filename(stored), display);
    }
}

#[test]
fn portable_filename_budget_and_fallbacks() {
    assert_eq!(sanitize_media_filename("../x\\COM¹.pdf"), "_COM¹.pdf");
    assert_eq!(sanitize_media_filename("a\n<b>:c*?. "), "a__b__c__");
    assert_eq!(sanitize_media_filename(".."), "_");
    assert_eq!(
        build_media_filename("7", &format!("{}.png", "🚀".repeat(80)), 55),
        "7_🚀🚀.png"
    );
    assert_eq!(build_media_filename("7", "abc", 16), "7_a9993e36");
    assert_eq!(
        fallback_media_filename(Some("a/b"), "photo", Some("image/png"), None),
        "a_b.png"
    );
    assert_eq!(
        fallback_media_filename(None, "video_note", None, Some("3")),
        "3_video_note.mp4"
    );
    assert_eq!(
        fallback_media_filename(Some("7"), "photo", Some("image/jpeg"), None),
        "7.jpg"
    );
    // The endings of the 9.16.0 image. An unknown type gets that of its kind.
    for (kind, mime, ending) in [
        ("document", "text/plain", "txt"),
        ("audio", "audio/x-wav", "wav"),
        ("document", "text/vcard", "vcf"),
        ("document", "Application/PDF", "pdf"),
        ("audio", "audio/mpeg", "mp3"),
        ("voice", "audio/ogg", "ogg"),
        ("document", "application/octet-stream", "bin"),
        ("sticker", "application/x-unknown", "webp"),
        ("document", "", "bin"),
    ] {
        assert_eq!(
            fallback_media_filename(Some("7"), kind, Some(mime), None),
            format!("7.{ending}"),
            "{mime}"
        );
    }
}

#[test]
fn checked_filenames_require_room_for_the_entire_id() {
    let id = "1234567890123456789";
    assert!(try_build_media_filename(id, "a.jpg", 16).is_err());
    assert!(try_build_media_filename("界", "a.jpg", 2).is_err());
    assert_eq!(try_build_media_filename(id, "a.jpg", id.len()).unwrap(), id);
    assert_eq!(
        try_build_media_filename(id, "a.jpg", id.len() + 4).unwrap(),
        format!("{id}.jpg")
    );
    assert_eq!(build_media_filename("a/b", "a.jpg", 2), "a_b");
}
