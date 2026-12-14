// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Value, constructor, e, json, rich_bytes, rich_text};

pub(super) fn page_button(e::PageButton::Button(b): &e::PageButton) -> Value {
    button("PageButton", &b.text, &b.r#type, b.style.as_ref())
}

pub(super) fn button(
    kind: &str,
    text: &e::RichText,
    action: &e::InlineButtonType,
    style: Option<&e::RichButtonStyle>,
) -> Value {
    let mut out = json!({"_":kind});
    out["text"] = rich_text(text);
    out["type"] = button_type(action);
    out["style"] = style
        .map(|e::RichButtonStyle::Style(s)| {
            json!({"_":"RichButtonStyle","bg_primary":s.bg_primary,"bg_danger":s.bg_danger,
            "bg_success":s.bg_success,"link":s.link})
        })
        .into();
    out
}

fn button_type(action: &e::InlineButtonType) -> Value {
    use e::InlineButtonType::*;
    match action {
        Url(v) => json!({"_":"InlineButtonTypeUrl","url":v.url}),
        UrlAuth(v) => json!({"_":"InlineButtonTypeUrlAuth","url":v.url,
            "fwd_text":v.fwd_text,"button_id":v.button_id}),
        InputInlineButtonTypeUrlAuth(v) => json!({"_":"InputInlineButtonTypeUrlAuth",
            "request_write_access":v.request_write_access,"url":v.url,
            "fwd_text":v.fwd_text,"bot":v.bot.as_ref().map(input_user)}),
        WebView(v) => json!({"_":"InlineButtonTypeWebView","url":v.url}),
        Callback(v) => json!({"_":"InlineButtonTypeCallback",
            "requires_password":v.requires_password,"data":rich_bytes(&v.data)}),
        SwitchInline(v) => {
            let peers = v.peer_types.as_ref().map(|types| {
                types
                    .iter()
                    .map(|p| json!({"_":constructor(p)}))
                    .collect::<Value>()
            });
            json!({"_":"InlineButtonTypeSwitchInline","query":v.query,
                "same_peer":v.same_peer,"peer_types":peers})
        }
        UserProfile(v) => json!({"_":"InlineButtonTypeUserProfile","user_id":v.user_id}),
        InputInlineButtonTypeUserProfile(v) => json!({"_":"InputInlineButtonTypeUserProfile",
            "user_id":input_user(&v.user_id)}),
        Copy(v) => json!({"_":"InlineButtonTypeCopy","copy_text":v.copy_text}),
        Game | Buy | Disabled => json!({"_":constructor(action)}),
    }
}

fn input_user(user: &e::InputUser) -> Value {
    match user {
        e::InputUser::Empty | e::InputUser::UserSelf => json!({"_":constructor(user)}),
        e::InputUser::User(u) => json!({"_":"InputUser","user_id":u.user_id}),
        e::InputUser::FromMessage(u) => json!({"_":"InputUserFromMessage",
            "user_id":u.user_id,"msg_id":u.msg_id,"peer":super::input_peer(&u.peer)}),
    }
}
