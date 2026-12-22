// SPDX-License-Identifier: GPL-3.0-or-later
//! The library drops a too-long replay and tells only its log. This test uses
//! the real library, so an upgrade that changes its words fails here.
use grammers_session::{
    types::{ChannelState, UpdatesState},
    updates::MessageBoxes,
};
use std::process::Command;
use ta_telegram::tl::{enums, types};

const LEVEL: &str = "TA_TEST_TOO_LONG_LEVEL";
const MARKER: &str = "MARKER difference=TooLong(";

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

fn replay() {
    use enums::updates::{ChannelDifference, Difference};
    boxes(815, vec![]).apply_difference(Difference::TooLong(types::updates::DifferenceTooLong {
        pts: 815,
    }));
    boxes(815, vec![]).apply_difference(Difference::Empty(types::updates::DifferenceEmpty {
        date: 1,
        seq: 1,
    }));
    let dialog = types::Dialog {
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
        pts: Some(815),
        draft: None,
        folder_id: None,
        ttl_period: None,
    };
    channel().apply_channel_difference(ChannelDifference::TooLong(
        types::updates::ChannelDifferenceTooLong {
            r#final: true,
            timeout: None,
            dialog: dialog.into(),
            messages: vec![message()],
            chats: chats(),
            users: vec![],
        },
    ));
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
}

/// A logger belongs to one process, so the test runs itself again as a child.
#[test]
fn a_dropped_replay_is_one_warning_without_an_id_a_title_or_a_message() {
    if let Ok(level) = std::env::var(LEVEL) {
        ta_say::log_archive(&level);
        ta_say::say!(Debug, "listener", "own debug line");
        replay();
        return;
    }
    let run = |level: &str| {
        let name = "a_dropped_replay_is_one_warning_without_an_id_a_title_or_a_message";
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(LEVEL, level)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let tail = "new messages arrive with the next backup; edits and deletions in the gap only with SYNC_DELETIONS_EDITS=true within SYNC_DELETIONS_EDITS_DAYS; a message posted and deleted in the gap is lost";
    let warning = |whose| {
        format!(
            " - telegram_archive.update_state - WARNING - Telegram dropped {whose} replay as too long; {tail}"
        )
    };
    let time = "2026-01-01 00:00:00".len();
    for (level, own) in [("DEBUG", 1), ("INFO", 0), ("WARNING", 0)] {
        let text = run(level);
        let lines: Vec<_> = text.lines().map(|l| &l[time..]).collect();
        assert_eq!(lines.len(), 2 + own, "{level}: {text}");
        let expected = [warning("the account"), warning("a channel's")];
        assert_eq!(lines[own..], expected, "{level}");
    }
    assert_eq!(run("ERROR"), "");
}
