// SPDX-License-Identifier: GPL-3.0-or-later
//! The library drops a too-long replay and tells only its log. This test uses
//! the real library, so an upgrade that changes its words fails here.
use grammers_session::{
    types::{ChannelState, UpdatesState},
    updates::MessageBoxes,
};
use ta_say::{Dropped, dropped_replay};
use ta_telegram::tl::{enums, types};

const MARKER: &str = "MARKER difference=TooLong( dialog: Dialog( pts: Some(314159)";

fn boxes(pts: i32, channels: Vec<ChannelState>) -> MessageBoxes {
    MessageBoxes::load(UpdatesState {
        pts,
        qts: 0,
        date: 1,
        seq: 1,
        channels,
    })
}

fn channel() -> MessageBoxes {
    boxes(0, vec![ChannelState { id: 4711, pts: 5 }])
}

fn message() -> enums::Message {
    types::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: true,
        legacy: false,
        id: 9,
        from_id: None,
        peer_id: types::PeerChannel { channel_id: 4711 }.into(),
        saved_peer_id: None,
        reply_to: None,
        date: 1,
        action: types::MessageActionCustomAction {
            message: MARKER.into(),
        }
        .into(),
        reactions: None,
        ttl_period: None,
    }
    .into()
}

fn chats() -> Vec<enums::Chat> {
    vec![
        types::ChatForbidden {
            id: 4711,
            title: MARKER.into(),
        }
        .into(),
    ]
}

/// The library's own records give the channel and its state.
#[test]
fn the_library_still_tells_which_replay_it_dropped() {
    use enums::updates::{ChannelDifference, Difference};
    ta_say::log_archive("WARNING");
    boxes(815, vec![]).apply_difference(Difference::TooLong(types::updates::DifferenceTooLong {
        pts: 900,
    }));
    let account = Dropped {
        channel: None,
        pts: Some(900),
    };
    assert_eq!(dropped_replay(), Some(account));
    boxes(815, vec![]).apply_difference(Difference::Empty(types::updates::DifferenceEmpty {
        date: 1,
        seq: 1,
    }));
    assert_eq!(dropped_replay(), None);
    let dialog = |pts| types::Dialog {
        pinned: false,
        unread_mark: false,
        view_forum_as_messages: false,
        peer: types::PeerChannel { channel_id: 4711 }.into(),
        top_message: 9,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 0,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        notify_settings: types::PeerNotifySettings {
            show_previews: None,
            silent: None,
            mute_until: None,
            ios_sound: None,
            android_sound: None,
            other_sound: None,
            stories_muted: None,
            stories_hide_sender: None,
            stories_ios_sound: None,
            stories_android_sound: None,
            stories_other_sound: None,
        }
        .into(),
        pts,
        draft: None,
        folder_id: None,
        ttl_period: None,
    };
    let apply = |dialog: enums::Dialog| {
        channel().apply_channel_difference(ChannelDifference::TooLong(
            types::updates::ChannelDifferenceTooLong {
                r#final: true,
                timeout: None,
                dialog,
                messages: vec![message()],
                chats: chats(),
                users: vec![],
            },
        ));
    };
    let dropped = |pts| {
        let channel = Some(4711);
        Some(Dropped { channel, pts })
    };
    apply(dialog(Some(815)).into());
    assert_eq!(dropped_replay(), dropped(Some(815)));
    // The library stops at a dialog without a state, after its record. The
    // number in the text of the message must not take that place.
    let folder = types::DialogFolder {
        pinned: false,
        folder: types::Folder {
            autofill_new_broadcasts: false,
            autofill_public_groups: false,
            autofill_new_correspondents: false,
            id: 1,
            title: MARKER.into(),
            photo: None,
        }
        .into(),
        peer: types::PeerChannel { channel_id: 4711 }.into(),
        top_message: 9,
        unread_muted_peers_count: 0,
        unread_unmuted_peers_count: 0,
        unread_muted_messages_count: 0,
        unread_unmuted_messages_count: 0,
    };
    for (dialog, expected) in [(dialog(None).into(), dropped(None)), (folder.into(), None)] {
        let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(dialog)));
        assert!(applied.is_err());
        assert_eq!(dropped_replay(), expected);
    }
    channel().apply_channel_difference(ChannelDifference::Difference(
        types::updates::ChannelDifference {
            r#final: true,
            pts: 6,
            timeout: None,
            new_messages: vec![message()],
            other_updates: vec![],
            chats: chats(),
            users: vec![],
        },
    ));
    assert_eq!(dropped_replay(), None);
}
