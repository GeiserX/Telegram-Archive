// SPDX-License-Identifier: GPL-3.0-or-later
//! The lines that show how far a backup is, with 9.16.0's words. They hold
//! counts only. LOG_CHAT_TITLES=true adds the title of a group or channel.
use crate::{Dialog, reason};
use serde_json::json;
use std::collections::HashSet;
use ta_backup::User;
use ta_config::Ids;

#[derive(Default)]
pub(crate) struct Progress {
    silent: bool,
    main: usize,
    archived: Vec<i64>,
    started: HashSet<i64>,
    topics: bool,
}

macro_rules! info {
    ($($arg:tt)*) => { ta_say::say!(Info, "telegram_backup", $($arg)*) };
}

impl Progress {
    pub(crate) fn silent() -> Self {
        Self {
            silent: true,
            ..Self::default()
        }
    }

    /// The chats of one list. The writer asks for both before the first chat.
    pub(crate) fn list(&mut self, archived: bool, chats: &[User], priority: &Ids) {
        if self.silent {
            return;
        }
        if !archived {
            self.main = chats.len();
            info!("Backing up {} dialogs after filtering", chats.len());
            let first = chats.iter().filter(|c| priority.contains(&c.id)).count();
            if first > 0 {
                info!("\u{1f4cc} {first} priority chat(s) will be processed first");
            }
            return;
        }
        self.archived = chats.iter().map(|c| c.id).collect();
        if self.main + self.archived.len() == 0 {
            info!("No dialogs to back up after filtering");
        } else if self.archived.is_empty() {
            info!("No additional archived dialogs to back up");
        }
    }

    /// `chat` is next, or its turn goes on, which adds no line. `both` is a
    /// chat in the regular and archived lists.
    pub(crate) fn start(&mut self, chat: i64, dialog: &Dialog, titles: bool, both: bool) {
        if !self.started.insert(chat) || self.silent {
            return;
        }
        if both {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "  Chat appears in both regular and archived dialog lists - treating as NOT archived"
            );
        }
        let entity = json!({
            "_": if chat > 0 { "User" } else { "Chat" },
            "title": dialog.name,
        });
        let title = ta_messages::chat_title_for_log(&entity, &json!({ "log_chat_titles": titles }));
        let total = self.archived.len();
        match self.archived.iter().position(|&id| id == chat) {
            Some(at) => {
                if at == 0 {
                    info!("Backing up {total} additional archived dialogs...");
                }
                info!("  [Archived {}/{total}]{title}", at + 1);
            }
            None => info!(
                "[{}/{}] Backing up{}{title}",
                self.started.len(),
                self.main,
                if dialog.archived { " (archived)" } else { "" }
            ),
        }
    }

    pub(crate) fn started(&self, chat: i64) -> bool {
        self.started.contains(&chat)
    }

    /// Once per run: before the first forum's topics are read again after its
    /// history, or before the folders of a run without a forum.
    pub(crate) fn topics(&mut self) {
        if !self.silent && !std::mem::replace(&mut self.topics, true) {
            info!("Checking for forum topics...");
        }
    }

    fn indent(&self, chat: i64) -> &'static str {
        if self.archived.contains(&chat) {
            "    "
        } else {
            "  "
        }
    }

    pub(crate) fn done(&self, chat: i64, new: usize) {
        // An archived chat without anything new adds no line.
        if !self.silent && (new > 0 || !self.archived.contains(&chat)) {
            info!("{}\u{2192} Backed up {new} new messages", self.indent(chat));
        }
    }

    /// Access was lost, so the chat keeps what it has.
    pub(crate) fn skipped(&self, chat: i64, error: &ta_telegram::Error) {
        let indent = self.indent(chat);
        ta_say::say!(
            Warn,
            "telegram_backup",
            "{indent}\u{2192} Skipped (no access): {}",
            reason(error)
        );
    }
}
