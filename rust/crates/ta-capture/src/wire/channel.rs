// SPDX-License-Identifier: GPL-3.0-or-later
//! PageBlockChannel embeds a Chat. Only copy known fields, including in
//! nested objects, so a new TL field cannot silently introduce a handle.
use super::{Value, e, input_peer, json, rich_bytes, rich_date};

// Scalar fields keep their TL names. Dates, bytes and nested constructors
// need separate handling to match the Python archive representation.
macro_rules! fields {
    ($name:literal, $v:ident, $($key:ident),+ $(,)?) => {{
        let mut out = json!({"_":$name});
        $(out[stringify!($key)] = json!($v.$key);)+
        out
    }};
}

pub(super) fn chat(chat: &e::Chat) -> Value {
    match chat {
        e::Chat::Empty(c) => fields!("ChatEmpty", c, id),
        e::Chat::Forbidden(c) => fields!("ChatForbidden", c, id, title),
        e::Chat::ChannelForbidden(c) => {
            let mut out = fields!(
                "ChannelForbidden",
                c,
                id,
                title,
                broadcast,
                megagroup,
                monoforum
            );
            out["until_date"] = c.until_date.and_then(rich_date).into();
            out
        }
        e::Chat::CommunityForbidden(c) => fields!("CommunityForbidden", c, id, title),
        e::Chat::Community(c) => {
            let mut out = fields!(
                "Community",
                c,
                id,
                title,
                creator,
                left,
                min,
                collapsed_in_dialogs
            );
            out["date"] = rich_date(c.date).into();
            out["photo"] = photo(&c.photo);
            out["admin_rights"] = c.admin_rights.as_ref().map(admin).into();
            out["default_banned_rights"] = c.default_banned_rights.as_ref().map(banned).into();
            out
        }
        e::Chat::Chat(c) => {
            let mut out = fields!(
                "Chat",
                c,
                id,
                title,
                participants_count,
                version,
                creator,
                left,
                deactivated,
                call_active,
                call_not_empty,
                noforwards
            );
            out["date"] = rich_date(c.date).into();
            out["photo"] = photo(&c.photo);
            out["migrated_to"] = c.migrated_to.as_ref().map(migration).into();
            out["admin_rights"] = c.admin_rights.as_ref().map(admin).into();
            out["default_banned_rights"] = c.default_banned_rights.as_ref().map(banned).into();
            out
        }
        e::Chat::Channel(c) => {
            let mut out = fields!(
                "Channel",
                c,
                id,
                title,
                username,
                creator,
                left,
                broadcast,
                verified,
                megagroup,
                restricted,
                signatures,
                min,
                scam,
                has_link,
                has_geo,
                slowmode_enabled,
                call_active,
                call_not_empty,
                fake,
                gigagroup,
                noforwards,
                join_to_send,
                join_request,
                forum,
                stories_hidden,
                stories_hidden_min,
                stories_unavailable,
                signature_profiles,
                autotranslation,
                broadcast_messages_allowed,
                monoforum,
                forum_tabs,
                in_news,
                forum_sidebar,
                participants_count,
                level,
                bot_verification_icon,
                send_paid_messages_stars,
                linked_monoforum_id,
                linked_community_id,
                pinned_msg_id
            );
            out["date"] = rich_date(c.date).into();
            out["photo"] = photo(&c.photo);
            out["subscription_until_date"] = c.subscription_until_date.and_then(rich_date).into();
            out["admin_rights"] = c.admin_rights.as_ref().map(admin).into();
            out["banned_rights"] = c.banned_rights.as_ref().map(banned).into();
            out["default_banned_rights"] = c.default_banned_rights.as_ref().map(banned).into();
            out["restriction_reason"] = c
                .restriction_reason
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .map(|e::RestrictionReason::Reason(r)| {
                            fields!("RestrictionReason", r, platform, reason, text)
                        })
                        .collect::<Value>()
                })
                .into();
            out["usernames"] = c
                .usernames
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .map(|e::Username::Username(u)| {
                            fields!(
                                "Username", u, username, editable, active, deletable, expired
                            )
                        })
                        .collect::<Value>()
                })
                .into();
            out["stories_max_id"] = c
                .stories_max_id
                .as_ref()
                .map(|e::RecentStory::Story(s)| fields!("RecentStory", s, live, max_id))
                .into();
            out["color"] = c.color.as_ref().map(color).into();
            out["profile_color"] = c.profile_color.as_ref().map(color).into();
            out["emoji_status"] = c.emoji_status.as_ref().map(emoji).into();
            out
        }
    }
}

fn photo(photo: &e::ChatPhoto) -> Value {
    match photo {
        e::ChatPhoto::Empty => json!({"_":"ChatPhotoEmpty"}),
        e::ChatPhoto::Photo(p) => {
            let mut out = fields!("ChatPhoto", p, photo_id, dc_id, has_video);
            out["stripped_thumb"] = p.stripped_thumb.as_deref().map(rich_bytes).into();
            out
        }
    }
}

fn migration(channel: &e::InputChannel) -> Value {
    match channel {
        e::InputChannel::Empty => json!({"_":"InputChannelEmpty"}),
        e::InputChannel::Channel(c) => fields!("InputChannel", c, channel_id),
        e::InputChannel::FromMessage(c) => json!({"_":"InputChannelFromMessage",
            "channel_id":c.channel_id,"msg_id":c.msg_id,"peer":input_peer(&c.peer)}),
    }
}

fn admin(e::ChatAdminRights::Rights(r): &e::ChatAdminRights) -> Value {
    fields!(
        "ChatAdminRights",
        r,
        change_info,
        post_messages,
        edit_messages,
        delete_messages,
        ban_users,
        invite_users,
        pin_messages,
        add_admins,
        anonymous,
        manage_call,
        other,
        manage_topics,
        post_stories,
        edit_stories,
        delete_stories,
        manage_direct_messages,
        manage_ranks,
        manage_linked_peers,
        manage_welcome_messages
    )
}

fn banned(e::ChatBannedRights::Rights(r): &e::ChatBannedRights) -> Value {
    let mut out = fields!(
        "ChatBannedRights",
        r,
        view_messages,
        send_messages,
        send_media,
        send_stickers,
        send_gifs,
        send_games,
        send_inline,
        embed_links,
        send_polls,
        change_info,
        invite_users,
        pin_messages,
        manage_topics,
        send_photos,
        send_videos,
        send_roundvideos,
        send_audios,
        send_voices,
        send_docs,
        send_plain,
        edit_rank,
        send_reactions,
        manage_linked_peers
    );
    out["until_date"] = rich_date(r.until_date).into();
    out
}

fn color(color: &e::PeerColor) -> Value {
    match color {
        e::PeerColor::Color(c) => fields!("PeerColor", c, color, background_emoji_id),
        e::PeerColor::Collectible(c) => fields!(
            "PeerColorCollectible",
            c,
            collectible_id,
            gift_emoji_id,
            background_emoji_id,
            accent_color,
            colors,
            dark_accent_color,
            dark_colors
        ),
        e::PeerColor::InputPeerColorCollectible(c) => {
            fields!("InputPeerColorCollectible", c, collectible_id)
        }
    }
}

fn emoji(status: &e::EmojiStatus) -> Value {
    let (mut out, until) = match status {
        e::EmojiStatus::Empty => return json!({"_":"EmojiStatusEmpty"}),
        e::EmojiStatus::Status(s) => (fields!("EmojiStatus", s, document_id), s.until),
        e::EmojiStatus::Collectible(s) => (
            fields!(
                "EmojiStatusCollectible",
                s,
                collectible_id,
                document_id,
                title,
                slug,
                pattern_document_id,
                center_color,
                edge_color,
                pattern_color,
                text_color
            ),
            s.until,
        ),
        e::EmojiStatus::InputEmojiStatusCollectible(s) => (
            fields!("InputEmojiStatusCollectible", s, collectible_id),
            s.until,
        ),
    };
    out["until"] = until.and_then(rich_date).into();
    out
}
