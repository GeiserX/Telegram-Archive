// SPDX-License-Identifier: GPL-3.0-or-later
mod cache;

#[path = "exclusions.rs"]
mod exclusions;

use crate::{
    CaptureError, Store,
    mapping::marked,
    migrations,
    transport::{Source, inaccessible},
};
use cache::Proof;
use std::{cmp::Reverse, collections::HashMap, time::Duration};
use ta_backup::{Folder, Result, User};
use ta_config::{AccountScopedConfig, ChatKind, FolderIncludeSnapshot, Ids};
use ta_telegram::{
    Backup, DialogCursor, Folder as Tab, Page, PeerId, PeerRef, Retry, tl::enums as e,
};

const SWEEP_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) struct Dialog {
    pub peer: PeerRef,
    pub migrated_to: Option<PeerRef>,
    pub kind: ChatKind,
    pub name: String,
    pub last: Option<String>,
    pub phone: Option<String>,
    pub deleted: bool,
    /// A partial user (`min`): a missing field says nothing.
    pub partial: bool,
    pub username: Option<String>,
    pub participants: Option<i32>,
    pub avatar: Option<ta_assets::avatar::Avatar>,
    pub forum: bool,
    pub archived: bool,
    pub date: i32,
}

impl Dialog {
    pub fn category(&self) -> &'static str {
        if self.kind.is_group {
            "group"
        } else if self.kind.is_channel {
            "channel"
        } else {
            "private"
        }
    }

    pub(crate) fn entity(peer: &e::Peer, users: &[e::User], chats: &[e::Chat]) -> Option<Self> {
        Self::resolve(peer, users, chats).map(|(dialog, _)| dialog)
    }

    // Partial peers can still be captured, but cannot authorize deletion.
    fn resolve(peer: &e::Peer, users: &[e::User], chats: &[e::Chat]) -> Option<(Self, bool)> {
        let complete;
        let mut d = Self {
            peer: PeerId::from(peer).to_ambient_ref(),
            migrated_to: None,
            kind: ChatKind::default(),
            name: String::new(),
            last: None,
            phone: None,
            deleted: false,
            partial: false,
            username: None,
            participants: None,
            avatar: None,
            forum: false,
            archived: false,
            date: 0,
        };
        match peer {
            e::Peer::User(p) => {
                let u = users.iter().find_map(|u| match u {
                    e::User::User(u) if u.id == p.user_id => Some(u),
                    _ => None,
                })?;
                complete = !u.min;
                d.peer = PeerRef::from(u);
                d.avatar = ta_assets::avatar::Avatar::user(u);
                d.name = u.first_name.clone().unwrap_or_default();
                d.last = u.last_name.clone();
                d.phone = u.phone.clone();
                d.deleted = u.deleted;
                d.partial = u.min;
                d.username = u.username.clone();
                d.kind.is_bot = u.bot;
                d.kind.is_user = !u.bot;
            }
            e::Peer::Chat(p) => {
                let c = chats.iter().find_map(|c| match c {
                    e::Chat::Chat(c) if c.id == p.chat_id => Some(c),
                    _ => None,
                })?;
                d.name = c.title.clone();
                complete = true;
                d.avatar = ta_assets::avatar::Avatar::chat(c);
                if let Some(e::InputChannel::Channel(target)) = &c.migrated_to
                    && PeerId::channel(target.channel_id).is_some()
                {
                    // Keep the account's live reference in memory only. A newly
                    // upgraded group may not have a separate peer cache entry.
                    let input: e::InputPeer = ta_telegram::tl::types::InputPeerChannel {
                        channel_id: target.channel_id,
                        access_hash: target.access_hash,
                    }
                    .into();
                    d.migrated_to = Some(PeerRef::from(input));
                }
                d.kind.is_group = true;
                d.participants = Some(c.participants_count);
            }
            e::Peer::Channel(p) => {
                let c = chats.iter().find_map(|c| match c {
                    e::Chat::Channel(c) if c.id == p.channel_id => Some(c),
                    _ => None,
                })?;
                complete = !c.min;
                d.peer = PeerRef::from(c);
                d.avatar = ta_assets::avatar::Avatar::channel(c);
                d.name = c.title.clone();
                d.username = c.username.clone();
                d.kind.is_group = c.megagroup;
                d.kind.is_channel = !c.megagroup;
                d.participants = c.participants_count;
                d.forum = c.forum;
            }
        }
        Some((d, complete))
    }
}

#[derive(Default)]
struct Rule {
    id: i32,
    title: String,
    emoticon: Option<String>,
    include: Ids,
    exclude: Ids,
    groups: bool,
    channels: bool,
    bots: bool,
    contacts: bool,
    others: bool,
    exclude_archived: bool,
}

fn ids(peers: impl Iterator<Item = e::InputPeer>, owner: i64) -> Ids {
    peers
        .filter_map(|p| match p {
            e::InputPeer::Empty => None,
            e::InputPeer::PeerSelf => Some(owner),
            other => PeerRef::from(other).id.bot_api_dialog_id(),
        })
        .collect()
}

impl Rule {
    fn new(filter: e::DialogFilter, owner: i64) -> Option<Self> {
        let (id, title, pinned, include, mut rule) = match filter {
            e::DialogFilter::Default => return None,
            e::DialogFilter::Chatlist(f) => (
                f.id,
                f.title,
                f.pinned_peers,
                f.include_peers,
                Self {
                    emoticon: f.emoticon,
                    ..Self::default()
                },
            ),
            e::DialogFilter::Filter(f) => (
                f.id,
                f.title,
                f.pinned_peers,
                f.include_peers,
                Self {
                    exclude: ids(f.exclude_peers.into_iter(), owner),
                    groups: f.groups,
                    channels: f.broadcasts,
                    bots: f.bots,
                    contacts: f.contacts,
                    others: f.non_contacts,
                    exclude_archived: f.exclude_archived,
                    emoticon: f.emoticon,
                    ..Self::default()
                },
            ),
        };
        let e::TextWithEntities::Entities(title) = title;
        rule.title = title.text;
        rule.id = id;
        rule.include = ids(pinned.into_iter().chain(include), owner);
        Some(rule)
    }

    fn matches(&self, id: i64, kind: &str, archived: bool, bot: bool, contact: bool) -> bool {
        if self.include.contains(&id) {
            return true;
        }
        if self.exclude.contains(&id) || (archived && self.exclude_archived) {
            return false;
        }
        match kind {
            "group" | "supergroup" => self.groups,
            "channel" => self.channels,
            "private" if bot => self.bots,
            "private" if contact => self.contacts,
            "private" => self.others,
            _ => false,
        }
    }
}

#[derive(PartialEq, Eq)]
enum ScanEnd {
    Complete,
    Limited,
}

#[derive(Default)]
pub(crate) struct Catalog {
    pub peers: HashMap<i64, Dialog>,
    order: Vec<i64>,
    rules: Vec<Rule>,
    folder_lookup_failed: bool,
    contacts: Ids,
    pub unresolved: usize,
    pub followed: Ids,
    excluded: Ids,
    // Excludes do not override exact CHAT_IDS entries. They only prevent
    // an unrequested peer from entering as an alternative spelling.
    excluded_alternates: Ids,
    included_alternates: Ids,
    exact_exclusions: std::collections::BTreeSet<ta_config::ExactExclusion>,
    // Direct whitelist entries and explicit synthetic additions are primary
    // even when archived. A regular peer must pass the normal filters.
    direct_admissions: Ids,
    primary: Ids,
    /// Chats that Telegram lists as regular and as archived. Regular wins.
    pub in_both_lists: Ids,
    /// CHAT_IDS entries corrected from the session, before any scan.
    corrected: usize,
}

impl Catalog {
    fn with_folders(
        response: ta_telegram::Result<e::messages::DialogFilters>,
        owner: i64,
        followed: Ids,
    ) -> std::result::Result<Self, CaptureError> {
        let mut catalog = Self {
            contacts: Ids::from([owner]),
            followed,
            ..Self::default()
        };
        match response {
            Ok(e::messages::DialogFilters::Filters(filters)) => {
                catalog.rules = filters
                    .filters
                    .into_iter()
                    .filter_map(|f| Rule::new(f, owner))
                    .collect();
            }
            // A failed optional lookup is different from a successful empty
            // folder list. Preserve both the live filter and the stored rows.
            // As in 9.x, a long FloodWait costs only the folders too.
            Err(
                ta_telegram::Error::Rpc { .. }
                | ta_telegram::Error::Flood { .. }
                | ta_telegram::Error::Disconnected
                | ta_telegram::Error::Protocol
                | ta_telegram::Error::Reply(_),
            ) => {
                catalog.folder_lookup_failed = true;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(catalog)
    }

    fn add_contacts(&mut self, answer: ta_telegram::Result<e::contacts::Contacts>) {
        match answer {
            Ok(e::contacts::Contacts::Contacts(c)) => {
                self.contacts.extend(c.users.iter().map(e::User::id));
            }
            Ok(_) => {}
            Err(e) => ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not fetch contacts for folder resolution: {}",
                crate::reason(&e)
            ),
        }
    }

    fn resolve(&mut self, config: &AccountScopedConfig<'_>) {
        if config.whitelist_mode() {
            self.excluded_alternates = config.account.filters.exclude_ids();
            self.included_alternates = config.account.filters.include_ids();
            return;
        }
        if self.folder_lookup_failed {
            return;
        }
        let configured: Ids = [
            &config.global,
            &config.private,
            &config.groups,
            &config.channels,
        ]
        .into_iter()
        .flat_map(|scope| scope.include_folder_ids.iter().copied())
        .collect();
        let missing = configured
            .iter()
            .filter(|&&id| !self.rules.iter().any(|r| i64::from(r.id) == id))
            .count();
        if missing > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "{missing} configured include folder id(s) are not among this account's Telegram folders; no chats are admitted through them"
            );
        }
        let union = |set: &Ids| {
            self.rules
                .iter()
                .filter(|r| set.contains(&i64::from(r.id)))
                .flat_map(|r| r.include.iter().copied())
                .collect()
        };
        config.update_folder_resolved_chat_ids(FolderIncludeSnapshot {
            global_ids: union(&config.global.include_folder_ids),
            group_ids: union(&config.groups.include_folder_ids),
            private_ids: union(&config.private.include_folder_ids),
            channel_ids: union(&config.channels.include_folder_ids),
        });
    }

    pub fn list(&self, archived: bool, config: &AccountScopedConfig<'_>) -> Vec<User> {
        let mut list: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|id| {
                let d = &self.peers[id];
                !self.excluded.contains(id)
                    && (d.archived && !self.primary.contains(id)) == archived
                    && (config.should_backup_chat(*id, d.kind)
                        || self.direct_admissions.contains(id)
                        || (d.archived
                            && self.primary.contains(id)
                            && !config.explicitly_excluded(*id, d.kind)))
            })
            .collect();
        if !archived {
            list.sort_by_key(|id| {
                (
                    !config.priority_chat_ids.contains(id),
                    Reverse(self.peers[id].date),
                )
            });
        }
        list.into_iter()
            .map(|id| {
                let d = &self.peers[&id];
                User {
                    id,
                    // Without a name the writer keeps the stored one, and
                    // `describe` fills a missing one from a partial user.
                    first_name: if d.category() == "private" && !d.deleted && !d.partial {
                        d.name.clone()
                    } else {
                        String::new()
                    },
                }
            })
            .collect()
    }

    pub async fn folders(&self, store: &Store) -> Result<Vec<Folder>> {
        if self.folder_lookup_failed {
            return Err(ta_backup::Error::Client);
        }
        let chats = store.chats().await?;
        Ok(self
            .rules
            .iter()
            .filter(|r| !r.title.is_empty())
            .map(|r| Folder {
                id: r.id,
                title: r.title.clone(),
                emoticon: r.emoticon.clone(),
                chat_ids: chats
                    .iter()
                    .filter_map(|(id, kind, archived, bot)| {
                        let bot = self.peers.get(id).map_or(*bot != 0, |d| d.kind.is_bot);
                        r.matches(*id, kind, *archived != 0, bot, self.contacts.contains(id))
                            .then_some(*id)
                    })
                    .collect(),
            })
            .collect())
    }

    // A migration supplies an exact channel ID. Never apply the configured
    // whitelist's bare-ID fallback to it, even if only one other kind matches.
    async fn lookup_followed(
        &mut self,
        source: &impl Source,
        wanted: &Ids,
    ) -> std::result::Result<(), CaptureError> {
        if wanted.is_empty() {
            return Ok(());
        }
        let hints: HashMap<_, _> = self
            .peers
            .values()
            .filter_map(|d| d.migrated_to)
            .filter_map(|p| Some((p.id.bot_api_dialog_id()?, p)))
            .collect();
        for &id in wanted {
            if self.peers.contains_key(&id) {
                continue;
            }
            let Some(peer) = migrations::channel(id) else {
                continue;
            };
            match source.followed_dialog(peer, hints.get(&id).copied()).await {
                Ok(Some(d)) if d.peer.id == peer && d.kind.is_group => self.insert(id, d),
                Ok(_) => (),
                // Only a rejected or stopped session ends the pass. Any other
                // error leaves this target pending for the next sweep, as 9.x
                // handles each target on its own.
                Err(e @ (ta_telegram::Error::Unauthorized | ta_telegram::Error::Stopped)) => {
                    return Err(e.into());
                }
                Err(e) => ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Followed supergroup is inaccessible this run: {}",
                    crate::reason(&e)
                ),
            }
        }
        Ok(())
    }

    pub(crate) async fn admit_followed(
        &mut self,
        source: &impl Source,
        wanted: &Ids,
    ) -> std::result::Result<Ids, CaptureError> {
        self.lookup_followed(source, wanted).await?;
        let admitted: Ids = wanted
            .iter()
            .copied()
            .filter(|id| {
                self.peers
                    .get(id)
                    .is_some_and(|d| d.kind.is_group && d.peer.id.bot_api_dialog_id() == Some(*id))
            })
            .collect();
        self.primary.extend(&admitted);
        self.direct_admissions.extend(&admitted);
        Ok(admitted)
    }

    pub(crate) fn only(&mut self, admitted: &Ids) {
        // Retain all peer details for folder membership on the additional pass.
        self.order.retain(|id| admitted.contains(id));
    }

    fn whitelist_match(&self, id: i64, wanted: &Ids) -> Option<i64> {
        if self.peers.contains_key(&id) {
            return Some(id);
        }
        // Never relax a collision when one of the configured IDs is found.
        // Check all forms in the bounded result before accepting an alternate.
        let mut matches = peer_forms(id).filter(|other| self.peers.contains_key(other));
        let candidate = matches.next()?;
        // A followed channel also reserves its bare ID. Even a failed or
        // excluded follow lookup must not let a third peer satisfy CHAT_IDS.
        (matches.next().is_none() && !self.reserved(id, wanted)).then_some(candidate)
    }

    /// Another setting uses a different form of this number.
    fn reserved(&self, id: i64, wanted: &Ids) -> bool {
        peer_forms(id).any(|other| {
            other != id
                && (wanted.contains(&other)
                    || self.followed.contains(&other)
                    || self.included_alternates.contains(&other)
                    || self.excluded_alternates.contains(&other))
        })
    }

    // Only classify possible duplicate spellings after discovery. The other
    // spelling may be a real, distinct peer on a later page or retry.
    fn duplicate_form(&self, id: i64, wanted: &Ids) -> bool {
        !self.peers.contains_key(&id)
            && peer_forms(id)
                .any(|other| wanted.contains(&other) && self.peers.contains_key(&other))
    }

    fn count_unresolved(&mut self) {
        self.unresolved = self
            .primary
            .iter()
            .filter(|id| !self.peers.contains_key(id))
            .count();
    }

    fn complete_whitelist(&mut self, wanted: &Ids) {
        self.primary = wanted.clone();
        let mut corrected = self.corrected;
        for &id in wanted {
            if self.duplicate_form(id, wanted) {
                self.primary.remove(&id);
            } else if let Some(found) = self.whitelist_match(id, wanted)
                && found != id
            {
                self.primary.remove(&id);
                self.primary.insert(found);
                self.direct_admissions.insert(found);
                corrected += 1;
            }
        }
        if corrected > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Whitelist: auto-corrected {corrected} configured ID(s) during dialog discovery."
            );
        }
    }

    fn report_missing(&self, pending: &Ids, wanted: &Ids, advice: &str) {
        let duplicates = pending
            .iter()
            .filter(|&&id| self.duplicate_form(id, wanted))
            .count();
        if duplicates > 0 {
            let detail = if duplicates == 1 {
                "configured chat was not found, but another configured chat has the same number"
            } else {
                "configured chats were not found, but each shares a number with another configured chat"
            };
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Whitelist: {duplicates} {detail}. If two entries mean the same chat, remove the wrong one from CHAT_IDS{advice}. Missing chats are not backed up. Write the full ID (-100... for a channel or supergroup, -... for a basic group)."
            );
        }
        let remaining = pending.intersection(&self.primary);
        let excluded = remaining
            .clone()
            .filter(|&&id| {
                peer_forms(id).any(|other| {
                    other != id
                        && self.peers.contains_key(&other)
                        && self.excluded_alternates.contains(&other)
                })
            })
            .count();
        if excluded > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Whitelist: {excluded} configured chat(s) are not backed up. The matching alternate ID is in an exclude list. To back up that chat, write its full ID in CHAT_IDS (-100... for a channel or supergroup, -... for a basic group)."
            );
        }
        let unresolved = remaining.count() - excluded;
        if unresolved > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Whitelist: {unresolved} configured chat(s) remain unresolvable and were skipped this run. Check CHAT_IDS{advice}. These chats are not backed up. Write the full ID (-100... for a channel or supergroup, -... for a basic group)."
            );
        }
    }

    async fn scan(
        &mut self,
        source: &impl WhitelistSource,
        wanted: &Ids,
        additions: &Ids,
        mut budget: usize,
    ) -> std::result::Result<ScanEnd, CaptureError> {
        // A new miss pays for one scan. Previously suppressed IDs can recover
        // in that same pass. A migration only matches its marked channel ID.
        // A number that is found, also under another form, is settled, as in
        // 9.16.2: the scan must not add a second chat for it.
        let candidates: Ids = wanted
            .iter()
            .copied()
            .filter(|id| !self.peers.contains_key(id))
            .flat_map(peer_forms)
            .chain(additions.iter().copied())
            .collect();
        let mut cursor = Some(DialogCursor::all());
        while let Some(c) = cursor {
            let page = source.fetch(c.with_limit(budget)).await?;
            let rows = DialogPage::from_raw(&page.raw)?;
            let excess = rows
                .dialogs
                .iter()
                .filter(|d| matches!(d, e::Dialog::Dialog(_)))
                .count()
                > budget;
            self.collect(rows, None, Some(&candidates), &mut budget)?;
            if budget == 0 && (excess || page.next.is_some()) {
                return Ok(ScanEnd::Limited);
            }
            if wanted.iter().all(|id| self.peers.contains_key(id))
                && additions.iter().all(|id| self.peers.contains_key(id))
            {
                break;
            }
            cursor = page.next;
        }
        Ok(ScanEnd::Complete)
    }

    async fn bounded_scan(
        &mut self,
        source: &impl WhitelistSource,
        wanted: &Ids,
        additions: &Ids,
        limit: i64,
    ) -> Option<ScanEnd> {
        // The deadline spans all pages. ta-telegram commits each returned
        // page's peers before yielding it, so cancellation preserves progress.
        let scan = self.scan(
            source,
            wanted,
            additions,
            usize::try_from(limit).unwrap_or(usize::MAX),
        );
        tokio::time::timeout(SWEEP_TIMEOUT, scan).await.ok()?.ok()
    }

    async fn fallback(
        &mut self,
        source: &impl WhitelistSource,
        store: &Store,
        wanted: &Ids,
        additions: &Ids,
        limit: i64,
    ) {
        let missing: Ids = wanted
            .iter()
            .copied()
            .filter(|id| !self.peers.contains_key(id))
            .collect();
        if limit <= 0 {
            self.complete_whitelist(wanted);
            self.report_missing(&missing, wanted, " (dialog scan disabled)");
            return;
        }
        let mut proof = Proof::load(store).await;
        let needs_followed = additions.iter().any(|id| !self.peers.contains_key(id));
        if missing.is_empty() && !needs_followed {
            if !proof.ids.is_empty() {
                Proof {
                    limit,
                    ..Proof::default()
                }
                .save(store)
                .await;
            }
            self.complete_whitelist(wanted);
            return;
        }

        // A larger scan may reach older dialogs. An interrupted attempt at
        // the new bound must not reinstate the stale suppression.
        if limit > proof.limit {
            proof.ids.clear();
        }
        let mut completed = None;
        let scanned = needs_followed || !missing.is_subset(&proof.ids);
        if scanned {
            completed = self.bounded_scan(source, wanted, additions, limit).await;
            if completed.is_none() {
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Whitelist dialog scan interrupted. Keeping partial results."
                );
            }
        }

        // Retry even if the scan was suppressed. Concurrent account activity
        // or an unrelated dialog may have supplied a missing peer reference.
        let mut pending: Ids = missing
            .into_iter()
            .filter(|id| !self.peers.contains_key(id))
            .collect();
        if !pending.is_empty() {
            source.retry(self, &pending, wanted).await;
            pending.retain(|id| !self.peers.contains_key(id));
        }
        self.complete_whitelist(wanted);
        // A larger limit helps only when the scan stopped at it: this one, or
        // the earlier one whose result still stands.
        let limited = match &completed {
            Some(end) => *end == ScanEnd::Limited,
            None => !scanned && proof.limited,
        };
        let advice = if limited {
            " or raise WHITELIST_RESOLVE_DIALOG_LIMIT"
        } else {
            ""
        };
        self.report_missing(&pending, wanted, advice);
        // An admitted alternate spelling may not have a chats row yet.
        // A restart must be able to discover it again before normalization.
        pending.retain(|&id| {
            self.whitelist_match(id, wanted)
                .is_none_or(|found| found == id)
        });
        // Reaching the limit proves absence up to that bound. Only a
        // larger limit or a new miss needs another scan.
        if completed.is_some() {
            proof = Proof {
                limit,
                limited,
                ids: pending,
            };
        } else {
            proof.ids.retain(|id| pending.contains(id));
        }
        proof.save(store).await;
    }

    pub(crate) fn insert(&mut self, id: i64, d: Dialog) {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.peers.entry(id) {
            self.order.push(id);
            slot.insert(d);
        }
    }

    fn collect(
        &mut self,
        page: DialogPage<'_>,
        tab: Option<(Tab, &AccountScopedConfig<'_>)>,
        pending: Option<&Ids>,
        budget: &mut usize,
    ) -> Result<()> {
        for dialog in page.dialogs {
            let e::Dialog::Dialog(d) = dialog else {
                continue;
            };
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            let id = marked(&d.peer)?;
            // A partial primary peer can have complete evidence in the archive.
            // insert() still keeps the regular dialog for capture.
            if pending.is_some_and(|ids| !ids.contains(&id)) || self.excluded.contains(&id) {
                continue;
            }
            let Some((mut entity, complete)) = Dialog::resolve(&d.peer, page.users, page.chats)
            else {
                continue;
            };
            if let Some((folder, config)) = tab {
                entity.archived = folder == Tab::Archived;
                if complete {
                    self.observe_exclusion(config, id, &entity);
                }
            } else {
                entity.archived = d.folder_id == Some(1);
            }
            entity.date = page
                .messages
                .iter()
                .find_map(|m| match m {
                    e::Message::Message(m) if m.id == d.top_message && m.peer_id == d.peer => {
                        Some(m.date)
                    }
                    e::Message::Service(m) if m.id == d.top_message && m.peer_id == d.peer => {
                        Some(m.date)
                    }
                    _ => None,
                })
                .unwrap_or_default();
            // A direct lookup in whitelist mode reads no list of chats.
            if tab.is_some() && entity.archived && self.peers.get(&id).is_some_and(|d| !d.archived)
            {
                self.in_both_lists.insert(id);
            }
            self.insert(id, entity);
        }
        Ok(())
    }
}

struct DialogPage<'a> {
    dialogs: &'a [e::Dialog],
    messages: &'a [e::Message],
    users: &'a [e::User],
    chats: &'a [e::Chat],
}

fn peer_forms(id: i64) -> impl Iterator<Item = i64> {
    PeerId::from_bot_api_dialog_id(id)
        .and_then(PeerId::bare_id)
        .into_iter()
        .flat_map(|n| [PeerId::user(n), PeerId::chat(n), PeerId::channel(n)])
        .flatten()
        .filter_map(PeerId::bot_api_dialog_id)
}

impl<'a> DialogPage<'a> {
    fn from_raw(raw: &'a e::messages::Dialogs) -> std::result::Result<Self, CaptureError> {
        Ok(match raw {
            e::messages::Dialogs::Dialogs(r) => Self {
                dialogs: &r.dialogs,
                messages: &r.messages,
                users: &r.users,
                chats: &r.chats,
            },
            e::messages::Dialogs::Slice(r) => Self {
                dialogs: &r.dialogs,
                messages: &r.messages,
                users: &r.users,
                chats: &r.chats,
            },
            e::messages::Dialogs::NotModified(_) => {
                return Err(CaptureError::Telegram("uncached dialogs".into()));
            }
        })
    }
}

type ScanPage = Page<e::messages::Dialogs, DialogCursor>;

trait WhitelistSource {
    async fn fetch(&self, cursor: DialogCursor) -> ta_telegram::Result<ScanPage>;
    async fn retry(&self, catalog: &mut Catalog, pending: &Ids, wanted: &Ids);
}

impl WhitelistSource for Backup<'_> {
    async fn fetch(&self, cursor: DialogCursor) -> ta_telegram::Result<ScanPage> {
        self.with_retry(Retry::ONCE).dialogs(cursor).await
    }

    async fn retry(&self, catalog: &mut Catalog, pending: &Ids, wanted: &Ids) {
        // Isolate failures so a bad peer cannot prevent later retries.
        for &id in pending {
            let _ = direct(self, catalog, &Ids::from([id])).await;
            // The scan may have taught the session another form of the number.
            if !catalog.peers.contains_key(&id)
                && let Ok(Some(form)) = known_form(self, catalog, id, wanted).await
            {
                let _ = direct(self, catalog, &Ids::from([form])).await;
            }
        }
    }
}

/// One peer's own failure: an inaccessible or invalid chat. Flood, transport,
/// authorization and server errors end the lookup instead.
fn peer_error(error: &ta_telegram::Error) -> bool {
    if matches!(error, ta_telegram::Error::Rpc { name, .. } if account_wide(name)) {
        return false;
    }
    inaccessible(error)
        || matches!(
            error,
            ta_telegram::Error::Rpc {
                code: 400 | 403 | 406,
                ..
            }
        )
}

/// A session or account failure. Telegram can send these with a peer
/// error's code, such as 406 for `AUTH_KEY_DUPLICATED`.
fn account_wide(name: &str) -> bool {
    matches!(
        name,
        "AUTH_KEY_DUPLICATED"
            | "AUTH_KEY_UNREGISTERED"
            | "AUTH_KEY_INVALID"
            | "AUTH_KEY_PERM_EMPTY"
            | "SESSION_REVOKED"
            | "SESSION_EXPIRED"
            | "SESSION_PASSWORD_NEEDED"
    ) || name.starts_with("USER_DEACTIVATED")
}

trait DirectSource {
    async fn peer(&self, id: PeerId) -> ta_telegram::Result<Option<PeerRef>>;
    async fn peer_dialogs(
        &self,
        peers: &[PeerRef],
    ) -> ta_telegram::Result<e::messages::PeerDialogs>;
    /// An accessible chat absent from both dialog folders, from its full info.
    async fn hidden_chat(&self, peer: PeerRef) -> ta_telegram::Result<Option<Dialog>>;
}

impl DirectSource for Backup<'_> {
    async fn peer(&self, id: PeerId) -> ta_telegram::Result<Option<PeerRef>> {
        Backup::peer(self, id).await
    }

    async fn peer_dialogs(
        &self,
        peers: &[PeerRef],
    ) -> ta_telegram::Result<e::messages::PeerDialogs> {
        Backup::peer_dialogs(self, peers).await
    }

    async fn hidden_chat(&self, peer: PeerRef) -> ta_telegram::Result<Option<Dialog>> {
        if peer.id.bot_api_dialog_id().is_some_and(|id| id > 0) {
            let e::users::UserFull::Full(full) = self.full_user(peer).await?;
            let e::UserFull::Full(user) = full.full_user;
            if Some(user.id) != peer.id.bare_id() {
                return Ok(None);
            }
            return Ok(Dialog::entity(&peer.id.into(), &full.users, &[]));
        }
        let e::messages::ChatFull::Full(full) = self.full_chat(peer).await?;
        if Some(full.full_chat.id()) != peer.id.bare_id() {
            return Ok(None);
        }
        Ok(Dialog::entity(
            &e::Peer::from(peer.id),
            &full.users,
            &full.chats,
        ))
    }
}

async fn direct(
    source: &impl DirectSource,
    catalog: &mut Catalog,
    wanted: &Ids,
) -> std::result::Result<(), CaptureError> {
    let mut refs = vec![];
    for &id in wanted {
        if let Some(peer) = PeerId::from_bot_api_dialog_id(id)
            && let Some(reference) = source.peer(peer).await?
        {
            refs.push(reference);
        }
    }
    let mut budget = usize::MAX;
    let mut failed = Ids::new();
    for chunk in refs.chunks(100) {
        let (replies, bad) = split(chunk, |c| async move { source.peer_dialogs(c).await }).await?;
        failed.extend(bad.into_iter().filter_map(|p| p.id.bot_api_dialog_id()));
        for e::messages::PeerDialogs::Dialogs(r) in &replies {
            catalog.collect(
                DialogPage {
                    dialogs: &r.dialogs,
                    messages: &r.messages,
                    users: &r.users,
                    chats: &r.chats,
                },
                None,
                Some(wanted),
                &mut budget,
            )?;
        }
    }
    // A cached peer can still be accessible after its dialog was removed.
    for peer in &refs {
        let Some(id) = peer.id.bot_api_dialog_id() else {
            continue;
        };
        if failed.contains(&id)
            || !wanted.contains(&id)
            || catalog.excluded.contains(&id)
            || catalog.peers.contains_key(&id)
        {
            continue;
        }
        match source.hidden_chat(*peer).await {
            Ok(Some(d)) => catalog.insert(id, d),
            Ok(None) => {}
            Err(e) if peer_error(&e) => not_fetched(&e),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The one other form of a configured number that this account's session knows,
/// as 9.16.2 looks it up. None when the session knows the number as written, or
/// more than one other form, or when another setting uses a form of it.
async fn known_form(
    source: &impl DirectSource,
    catalog: &Catalog,
    id: i64,
    wanted: &Ids,
) -> ta_telegram::Result<Option<i64>> {
    if catalog.reserved(id, wanted) {
        return Ok(None);
    }
    let mut found = None;
    for form in peer_forms(id) {
        let Some(peer) = PeerId::from_bot_api_dialog_id(form) else {
            continue;
        };
        if source.peer(peer).await?.is_some() && (form == id || found.replace(form).is_some()) {
            return Ok(None);
        }
    }
    Ok(found)
}

/// Read the configured chats that the session knows under another form of
/// their number. Returns the IDs to look for, with those entries corrected.
async fn direct_forms(
    source: &impl DirectSource,
    catalog: &mut Catalog,
    configured: &Ids,
) -> std::result::Result<Ids, CaptureError> {
    let mut forms = HashMap::new();
    for &id in configured {
        if !catalog.peers.contains_key(&id)
            && let Some(form) = known_form(source, catalog, id, configured).await?
        {
            forms.insert(id, form);
        }
    }
    direct(source, catalog, &forms.values().copied().collect()).await?;
    forms.retain(|_, form| catalog.peers.contains_key(form));
    catalog.corrected = forms.len();
    catalog.direct_admissions.extend(forms.values());
    Ok(configured
        .iter()
        .map(|id| *forms.get(id).unwrap_or(id))
        .collect())
}

fn not_fetched(error: &ta_telegram::Error) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "  \u{2192} Could not fetch included chat: {}",
        crate::reason(error)
    );
}

// One bad peer fails its whole chunk. Ask for each peer alone then, as
// `retry` does, so only the failing peer is skipped. Returns the replies
// and the peers that failed on their own. `fetch` is a plain closure over
// one lifetime, not `AsyncFnMut`: the scheduler needs this future to be
// `Send`, which `AsyncFnMut` cannot show.
async fn split<'c, T, R, F>(
    chunk: &'c [T],
    mut fetch: impl FnMut(&'c [T]) -> F,
) -> ta_telegram::Result<(Vec<R>, Vec<&'c T>)>
where
    F: Future<Output = ta_telegram::Result<R>>,
{
    match fetch(chunk).await {
        Ok(r) => return Ok((vec![r], vec![])),
        Err(e) if !peer_error(&e) => return Err(e),
        Err(e) if chunk.len() == 1 => {
            not_fetched(&e);
            return Ok((vec![], chunk.iter().collect()));
        }
        Err(_) => {}
    }
    let (mut found, mut failed) = (vec![], vec![]);
    for one in chunk {
        match fetch(std::slice::from_ref(one)).await {
            Ok(r) => found.push(r),
            Err(e) if peer_error(&e) => {
                not_fetched(&e);
                failed.push(one);
            }
            Err(e) => return Err(e),
        }
    }
    Ok((found, failed))
}

// The scheduled backup runs discovery on a multi-threaded runtime, so the
// discovery future must be Send. This stops building if it is not.
#[cfg(test)]
#[allow(dead_code)]
fn discover_is_send(source: Backup<'_>, config: &AccountScopedConfig<'_>, store: &Store) {
    fn send<T: Send>(_: &T) {}
    send(&discover(source, config, 0, Ids::new(), store));
}

pub(crate) async fn discover(
    source: Backup<'_>,
    config: &AccountScopedConfig<'_>,
    owner: i64,
    followed: Ids,
    store: &Store,
) -> std::result::Result<Catalog, CaptureError> {
    let mut catalog = Catalog::with_folders(source.dialog_filters().await, owner, followed)?;
    if catalog.rules.iter().any(|f| f.contacts || f.others) {
        catalog.add_contacts(source.contacts().await);
    }
    catalog.resolve(config);
    if config.whitelist_mode() {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Whitelist mode: fetching {} chat(s) directly",
            config.chat_ids.len()
        );
        let additions = migrations::additions(config, &catalog.followed);
        let limit = config.base.whitelist_resolve_dialog_limit;
        direct(&source, &mut catalog, &config.chat_ids).await?;
        let wanted = direct_forms(&source, &mut catalog, &config.chat_ids).await?;
        if limit > 0 {
            catalog.lookup_followed(&source, &additions).await?;
        }
        catalog
            .fallback(&source, store, &wanted, &additions, limit)
            .await;
        catalog.count_unresolved();
        // The normal admission step retries missing followed peers separately.
    } else {
        let mut budget = usize::MAX;
        for tab in [Tab::Main, Tab::Archived] {
            let archived = tab == Tab::Archived;
            ta_say::say!(
                Info,
                "telegram_backup",
                "Fetching {}...",
                if archived {
                    "archived dialogs"
                } else {
                    "dialog list"
                }
            );
            let mut found = 0;
            let mut cursor = Some(DialogCursor::first(tab));
            while let Some(c) = cursor {
                let page = source
                    .with_short_floods(config.base.media.dialog_flood_sleep_threshold)
                    .dialogs(c)
                    .await?;
                cursor = page.next;
                let rows = DialogPage::from_raw(&page.raw)?;
                found += rows.dialogs.len();
                catalog.collect(rows, Some((tab, config)), None, &mut budget)?;
            }
            ta_say::say!(
                Info,
                "telegram_backup",
                "Found {found} {} dialogs",
                if archived { "archived" } else { "total" }
            );
        }
        admit_includes(&source, &mut catalog, config).await?;
    }
    Ok(catalog)
}

async fn admit_includes(
    source: &impl DirectSource,
    catalog: &mut Catalog,
    config: &AccountScopedConfig<'_>,
) -> std::result::Result<(), CaptureError> {
    // As for regular dialogs, global includes override per-type includes.
    // Only explicit IDs can cause a lookup outside the dialog lists.
    let mut includes = config.global.include_ids.clone();
    if includes.is_empty() && config.global.include_folder_ids.is_empty() {
        for scope in [&config.private, &config.groups, &config.channels] {
            includes.extend(&scope.include_ids);
        }
    } else {
        let folders = config.folder_snapshot();
        let inactive = config
            .include_ids()
            .difference(&includes)
            .filter(|id| !folders.global_ids.contains(id))
            .count();
        if inactive > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "{inactive} per-type include ID(s) ignored because a global include list is set. Add these chats to the global list to back them up."
            );
        }
    }
    let missing = includes
        .iter()
        .filter(|id| !catalog.peers.contains_key(id))
        .copied()
        .collect();
    direct(source, catalog, &missing).await?;
    catalog.primary = includes;
    catalog.count_unresolved();
    if catalog.unresolved > 0 {
        let count = catalog.unresolved;
        let noun = if count == 1 { "entry" } else { "entries" };
        ta_say::say!(
            Warn,
            "telegram_backup",
            "{count} unmatched {noun} in the include lists. These chats are not backed up. Write the full ID shown in the archive (-100... for a channel or supergroup, -... for a basic group)."
        );
    }
    // A directly resolved include, absent from both lists, is synthetic.
    catalog.direct_admissions = missing
        .iter()
        .filter(|id| {
            catalog
                .peers
                .get(id)
                .is_some_and(|d| !config.explicitly_excluded(**id, d.kind))
        })
        .copied()
        .collect();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ta_config::Config;
    use ta_telegram::tl::{Deserializable, Serializable, types as t};

    #[tokio::test]
    async fn failed_folder_lookup_keeps_previous_admissions_and_does_not_clear_folders() {
        let cfg = Config::from_map([("INCLUDE_FOLDER_IDS", "2")]).unwrap();
        let scope = cfg.for_account(1).unwrap();
        scope.update_folder_resolved_chat_ids(FolderIncludeSnapshot {
            global_ids: Ids::from([-91]),
            ..Default::default()
        });
        let mut catalog =
            Catalog::with_folders(Err(ta_telegram::Error::Disconnected), 1, Ids::from([-92]))
                .unwrap();
        catalog.resolve(&scope);
        assert!(scope.folder_snapshot().global_ids.contains(&-91));
        assert!(catalog.followed.contains(&-92));
        assert!(matches!(
            catalog.folders(&store().await).await,
            Err(ta_backup::Error::Client)
        ));
        let mut empty = Catalog::default();
        empty.resolve(&scope);
        assert!(scope.folder_snapshot().global_ids.is_empty());
        let flood = ta_telegram::Error::Flood {
            seconds: 4000,
            premium: false,
        };
        let catalog = Catalog::with_folders(Err(flood), 1, Ids::default()).unwrap();
        assert!(catalog.folder_lookup_failed);
        assert!(
            Catalog::with_folders(Err(ta_telegram::Error::Unauthorized), 1, Ids::default())
                .is_err()
        );
    }

    fn chat(id: i64) -> e::Chat {
        t::Chat {
            creator: false,
            left: false,
            deactivated: false,
            call_active: false,
            call_not_empty: false,
            noforwards: false,
            id,
            title: format!("Room {id}"),
            photo: e::ChatPhoto::Empty,
            participants_count: 7,
            date: 3,
            version: 1,
            migrated_to: None,
            admin_rights: None,
            default_banned_rights: None,
        }
        .into()
    }

    fn dialog(id: i64) -> e::Dialog {
        let peer: e::Peer = PeerId::chat(id).unwrap().into();
        // Empty flags, peer, top message, six counters, empty notify settings.
        let mut raw = 0_i32.to_bytes();
        raw.extend(peer.to_bytes());
        raw.extend([0; 7 * 4]);
        raw.extend(
            e::PeerNotifySettings::Settings(t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap())
                .to_bytes(),
        );
        t::Dialog::from_bytes(&raw).unwrap().into()
    }

    /// Fails a peer_dialogs batch that holds a bad peer, as Telegram does.
    #[derive(Default)]
    struct Direct {
        bad: HashMap<i64, (i32, &'static str)>,
        flood: Ids,
        hidden: Ids,
        /// What the session knows. None: every peer.
        known: Option<Ids>,
        batches: std::cell::RefCell<Vec<usize>>,
        lookups: std::cell::RefCell<Vec<i64>>,
    }

    impl DirectSource for Direct {
        async fn peer(&self, id: PeerId) -> ta_telegram::Result<Option<PeerRef>> {
            let marked = id.bot_api_dialog_id().unwrap();
            let known = self.known.as_ref().is_none_or(|k| k.contains(&marked));
            Ok(known.then(|| id.to_ambient_ref()))
        }

        async fn peer_dialogs(
            &self,
            peers: &[PeerRef],
        ) -> ta_telegram::Result<e::messages::PeerDialogs> {
            self.batches.borrow_mut().push(peers.len());
            let ids: Vec<i64> = peers
                .iter()
                .filter_map(|p| p.id.bot_api_dialog_id())
                .collect();
            if let Some(&(code, name)) = ids.iter().find_map(|id| self.bad.get(id)) {
                return Err(ta_telegram::Error::Rpc {
                    code,
                    name: name.into(),
                    value: None,
                });
            }
            if ids.iter().any(|id| self.flood.contains(id)) {
                return Err(ta_telegram::Error::Flood {
                    seconds: 5,
                    premium: false,
                });
            }
            let shown: Vec<i64> = ids
                .into_iter()
                .filter(|id| !self.hidden.contains(id))
                .map(|id| -id)
                .collect();
            Ok(t::messages::PeerDialogs {
                dialogs: shown.iter().copied().map(dialog).collect(),
                messages: vec![],
                chats: shown.iter().copied().map(chat).collect(),
                users: vec![],
                state: t::updates::State {
                    pts: 0,
                    qts: 0,
                    date: 0,
                    seq: 0,
                    unread_count: 0,
                }
                .into(),
            }
            .into())
        }

        async fn hidden_chat(&self, peer: PeerRef) -> ta_telegram::Result<Option<Dialog>> {
            let id = peer.id.bot_api_dialog_id().unwrap();
            self.lookups.borrow_mut().push(id);
            Ok(self.hidden.contains(&id).then(|| test_peer(id)))
        }
    }

    #[tokio::test]
    async fn cached_whitelist_user_resolves_without_a_dialog() {
        let wanted = Ids::from([123456789]);
        let source = Direct {
            hidden: wanted.clone(),
            ..Default::default()
        };
        let mut catalog = Catalog::default();
        direct(&source, &mut catalog, &wanted).await.unwrap();
        assert!(
            catalog.peers.contains_key(&123456789),
            "cached user missing"
        );
        assert_eq!(source.lookups.take(), [123456789]);
    }

    /// A number in the wrong form is found through the session, as in 9.16.2:
    /// no dialog scan, so its limit does not matter.
    #[tokio::test]
    async fn a_form_that_the_session_knows_needs_no_scan() {
        let channel = -1_000_000_000_007;
        for (written, real) in [(7, channel), (-7, channel), (channel, 7), (7, -7)] {
            let cfg = Config::from_map([("CHAT_IDS", written.to_string())]).unwrap();
            let scope = cfg.for_account(1).unwrap();
            for limit in [0, 1] {
                let direct_source = Direct {
                    known: Some(Ids::from([real])),
                    hidden: Ids::from([real]),
                    ..Default::default()
                };
                let mut catalog = Catalog::default();
                catalog.resolve(&scope);
                let wanted = direct_forms(&direct_source, &mut catalog, &scope.chat_ids)
                    .await
                    .unwrap();
                // Without a page in the script a scan panics.
                let store = store().await;
                let log = ta_say::capture();
                catalog
                    .fallback(&Script::default(), &store, &wanted, &Ids::new(), limit)
                    .await;
                let seen: Ids = catalog.list(false, &scope).iter().map(|d| d.id).collect();
                assert_eq!(seen, Ids::from([real]), "CHAT_IDS={written}");
                catalog.count_unresolved();
                assert_eq!(catalog.unresolved, 0);
                assert_eq!(
                    log.take(),
                    [
                        "WARNING - telegram_archive.telegram_backup - Whitelist: auto-corrected 1 configured ID(s) during dialog discovery."
                    ]
                );
            }
        }
    }

    /// 9.16.2 keeps the chat that the session knows, also when the scan for
    /// another entry meets a chat with the number exactly as written.
    #[tokio::test]
    async fn a_scan_for_another_entry_adds_no_second_chat_for_a_corrected_number() {
        let cfg = Config::from_map([("CHAT_IDS", "7,8")]).unwrap();
        let scope = cfg.for_account(1).unwrap();
        let session = Direct {
            known: Some(Ids::from([-7])),
            hidden: Ids::from([-7]),
            ..Default::default()
        };
        let mut catalog = Catalog::default();
        catalog.resolve(&scope);
        let wanted = direct_forms(&session, &mut catalog, &scope.chat_ids)
            .await
            .unwrap();
        let source = Script::default();
        source.pages.borrow_mut().push_back(Ok(user_page(7, true)));
        source.pages.borrow_mut().push_back(Ok(user_page(8, false)));
        let store = store().await;
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 10)
            .await;
        assert!(source.pages.borrow().is_empty(), "the scan must read both");
        let seen: Ids = [false, true]
            .into_iter()
            .flat_map(|archived| catalog.list(archived, &scope))
            .map(|d| d.id)
            .collect();
        assert_eq!(seen, Ids::from([-7, 8]));
        assert_eq!(catalog.primary, Ids::from([-7, 8]));
    }

    #[tokio::test]
    async fn a_form_that_the_session_knows_is_refused_when_it_is_ambiguous() {
        let channel = -1_000_000_000_007;
        for (settings, known) in [
            // Two other forms, or the number exactly as written.
            (vec![("CHAT_IDS", "7")], vec![-7, channel]),
            (vec![("CHAT_IDS", "7")], vec![7, channel]),
            // Another setting uses a form of the number.
            (vec![("CHAT_IDS", "7,-7")], vec![channel]),
            (
                vec![("CHAT_IDS", "7"), ("GROUPS_EXCLUDE_CHAT_IDS", "-7")],
                vec![-7],
            ),
        ] {
            let cfg = Config::from_map(settings.clone()).unwrap();
            let scope = cfg.for_account(1).unwrap();
            let source = Direct {
                known: Some(known.into_iter().collect()),
                ..Default::default()
            };
            let mut catalog = Catalog::default();
            catalog.resolve(&scope);
            let wanted = direct_forms(&source, &mut catalog, &scope.chat_ids)
                .await
                .unwrap();
            assert_eq!(wanted, scope.chat_ids, "{settings:?}");
            assert!(catalog.peers.is_empty(), "{settings:?}");
        }
        // A known form that Telegram refuses stays with the scan.
        let source = Direct {
            known: Some(Ids::from([-7])),
            bad: HashMap::from([(-7, (406, "CHANNEL_PRIVATE"))]),
            ..Default::default()
        };
        let mut catalog = Catalog::default();
        let wanted = direct_forms(&source, &mut catalog, &Ids::from([7])).await;
        assert_eq!(wanted.unwrap(), Ids::from([7]));
        assert_eq!(catalog.corrected, 0);
    }

    #[tokio::test]
    async fn one_bad_peer_costs_only_itself_and_a_hidden_group_still_resolves() {
        let source = Direct {
            bad: HashMap::from([
                (-2, (400, "PEER_ID_INVALID")),
                (-3, (406, "CHANNEL_PRIVATE")),
            ]),
            hidden: Ids::from([-4]),
            ..Default::default()
        };
        let mut catalog = Catalog::default();
        direct(&source, &mut catalog, &Ids::from([-1, -2, -3, -4]))
            .await
            .unwrap();
        let found: Ids = catalog.peers.keys().copied().collect();
        assert_eq!(found, Ids::from([-1, -4]));
        // The failed batch of 4 is retried one peer at a time.
        assert_eq!(source.batches.take(), [4, 1, 1, 1, 1]);
        // Only the accessible peer missing from the dialogs gets a full lookup.
        assert_eq!(source.lookups.take(), [-4]);
    }

    /// A chat of CHAT_IDS that Telegram refuses is said once each, by its
    /// error and never by its id.
    #[tokio::test]
    async fn a_refused_included_chat_is_logged_with_its_error() {
        let source = Direct {
            bad: HashMap::from([
                (-2, (400, "PEER_ID_INVALID")),
                (-3, (406, "CHANNEL_PRIVATE")),
            ]),
            ..Default::default()
        };
        let log = ta_say::capture();
        direct(&source, &mut Catalog::default(), &Ids::from([-1, -2, -3]))
            .await
            .unwrap();
        let mut said = log.take();
        said.sort();
        assert_eq!(
            said,
            [
                "WARNING - telegram_archive.telegram_backup -   \u{2192} Could not fetch included chat: Telegram RPC 400: PEER_ID_INVALID",
                "WARNING - telegram_archive.telegram_backup -   \u{2192} Could not fetch included chat: Telegram RPC 406: CHANNEL_PRIVATE",
            ]
        );
        direct(&source, &mut Catalog::default(), &Ids::from([-2]))
            .await
            .unwrap();
        assert_eq!(log.take().len(), 1, "a chunk of one");
    }

    #[test]
    fn a_missing_include_folder_and_failed_contacts_are_logged() {
        let cfg = Config::from_map([
            ("INCLUDE_FOLDER_IDS", "2,3"),
            ("GROUPS_INCLUDE_FOLDER_IDS", "3"),
        ])
        .unwrap();
        let mut catalog = Catalog::default();
        let log = ta_say::capture();
        catalog.resolve(&cfg.for_account(1).unwrap());
        catalog.add_contacts(Err(ta_telegram::Error::Disconnected));
        let failed = format!(
            "WARNING - telegram_archive.telegram_backup - Could not fetch contacts for folder resolution: {}",
            ta_telegram::Error::Disconnected
        );
        assert_eq!(
            log.take(),
            [
                "WARNING - telegram_archive.telegram_backup - 2 configured include folder id(s) are not among this account's Telegram folders; no chats are admitted through them",
                &failed,
            ]
        );
        // Without a folder setting nothing is missing.
        let cfg = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
        Catalog::default().resolve(&cfg.for_account(1).unwrap());
        assert!(log.take().is_empty());
    }

    #[tokio::test]
    async fn flood_and_server_errors_still_end_the_direct_lookup() {
        for source in [
            Direct {
                flood: Ids::from([-2]),
                ..Default::default()
            },
            Direct {
                bad: HashMap::from([(-2, (500, "INTERNAL"))]),
                ..Default::default()
            },
        ] {
            let mut catalog = Catalog::default();
            assert!(
                direct(&source, &mut catalog, &Ids::from([-1, -2]))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn a_session_error_with_a_peer_error_code_ends_the_direct_lookup() {
        for (code, name) in [
            (406, "AUTH_KEY_DUPLICATED"),
            (400, "USER_DEACTIVATED_BAN"),
            (403, "SESSION_REVOKED"),
        ] {
            let source = Direct {
                bad: HashMap::from([(-2, (code, name))]),
                ..Default::default()
            };
            let mut catalog = Catalog::default();
            let result = direct(&source, &mut catalog, &Ids::from([-1, -2])).await;
            assert!(result.is_err(), "{name} must end the lookup");
            // The whole batch fails once and is not split per peer.
            assert_eq!(source.batches.take(), [2], "{name}");
        }
    }

    #[derive(Default)]
    struct Script {
        pages: std::cell::RefCell<std::collections::VecDeque<ta_telegram::Result<ScanPage>>>,
        delay: Duration,
        retries: std::cell::RefCell<Vec<Ids>>,
        recovered: Ids,
    }

    impl WhitelistSource for Script {
        async fn fetch(&self, _: DialogCursor) -> ta_telegram::Result<ScanPage> {
            tokio::time::sleep(self.delay).await;
            self.pages
                .borrow_mut()
                .pop_front()
                .expect("unexpected scan")
        }

        async fn retry(&self, catalog: &mut Catalog, pending: &Ids, _: &Ids) {
            self.retries.borrow_mut().push(pending.clone());
            for &id in pending.intersection(&self.recovered) {
                catalog.insert(id, test_peer(id));
            }
        }
    }

    fn group(id: i64) -> Dialog {
        Dialog::entity(&PeerId::chat(id).unwrap().into(), &[], &[chat(id)]).unwrap()
    }

    fn user(id: i64) -> e::User {
        let mut raw = vec![0; 8];
        raw.extend(id.to_bytes());
        t::User::from_bytes(&raw).unwrap().into()
    }

    pub(super) fn test_peer(id: i64) -> Dialog {
        let peer = PeerId::from_bot_api_dialog_id(id).unwrap();
        if id > 0 {
            return Dialog::entity(&peer.into(), &[user(id)], &[]).unwrap();
        }
        let mut d = group(peer.bare_id().unwrap());
        d.peer = peer.to_ambient_ref();
        d
    }

    fn user_page(id: i64, more: bool) -> ScanPage {
        let mut result = page(&[id], more);
        let e::messages::Dialogs::Dialogs(rows) = &mut result.raw else {
            unreachable!()
        };
        let e::Dialog::Dialog(row) = &mut rows.dialogs[0] else {
            unreachable!()
        };
        row.peer = PeerId::user(id).unwrap().into();
        rows.chats.clear();
        rows.users.push(user(id));
        result
    }

    fn page(ids: &[i64], more: bool) -> ScanPage {
        let dialogs = ids
            .iter()
            .map(|&id| {
                let mut row = dialog(id);
                if let e::Dialog::Dialog(d) = &mut row {
                    d.folder_id = Some(1);
                }
                row
            })
            .collect();
        Page {
            raw: e::messages::Dialogs::Dialogs(t::messages::Dialogs {
                dialogs,
                messages: vec![],
                chats: ids.iter().copied().map(chat).collect(),
                users: vec![],
            }),
            next: more.then(DialogCursor::all),
        }
    }

    #[tokio::test]
    async fn missing_active_includes_warn_after_direct_lookup_on_every_run() {
        const CHILD: &str = "TA_TEST_MISSING_INCLUDES";
        if std::env::var_os(CHILD).is_some() {
            for key in ["GLOBAL_INCLUDE_CHAT_IDS", "GROUPS_INCLUDE_CHAT_IDS"] {
                let cfg = Config::from_map([
                    (key, "-7,-8,-9"),
                    (
                        "PRIVATE_INCLUDE_CHAT_IDS",
                        if key.starts_with("GLOBAL") { "-10" } else { "" },
                    ),
                ])
                .unwrap();
                for _ in 0..2 {
                    let scope = cfg.for_account(1).unwrap();
                    let source = Direct {
                        bad: HashMap::from([
                            (-7, (400, "PEER_ID_INVALID")),
                            (-8, (400, "PEER_ID_INVALID")),
                        ]),
                        ..Default::default()
                    };
                    let mut catalog = Catalog::default();
                    admit_includes(&source, &mut catalog, &scope).await.unwrap();
                    assert!(
                        catalog.peers.contains_key(&-9),
                        "direct lookup should resolve the third entry"
                    );
                }
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "dialogs::tests::missing_active_includes_warn_after_direct_lookup_on_every_run",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        // Only the two global sweeps suppress a per-type entry. All four
        // sweeps still have two unmatched entries after direct lookup.
        assert_eq!(err.matches("1 per-type include").count(), 2, "{err}");
        assert_eq!(err.matches(" include list").count(), 6, "{err}");
        let warnings: Vec<_> = err
            .lines()
            .filter(|line| line.contains("2 unmatched"))
            .collect();
        assert_eq!(warnings.len(), 4, "missing per-run include warning: {err}");
        for line in warnings {
            assert!(
                line.contains("2 ")
                    && line.contains("not backed up")
                    && line.contains("full ID")
                    && line.contains("-100...")
                    && line.contains("basic group")
                    && !line.contains('7')
                    && !line.contains('8')
                    && !line.contains('9'),
                "{line}"
            );
        }
    }

    #[tokio::test]
    async fn global_includes_override_per_type_in_all_dialog_locations() {
        for global in ["GLOBAL_INCLUDE_CHAT_IDS", "GLOBAL_INCLUDE_FOLDER_IDS"] {
            for location in ["regular", "archived", "absent"] {
                for excluded in [false, true] {
                    let cfg = Config::from_map([
                        (global, "7"),
                        ("GROUPS_INCLUDE_CHAT_IDS", "-7"),
                        ("GROUPS_INCLUDE_FOLDER_IDS", "3"),
                        ("EXCLUDE_CHAT_IDS", if excluded { "7" } else { "" }),
                    ])
                    .unwrap();
                    let scope = cfg.for_account(1).unwrap();
                    scope.update_folder_resolved_chat_ids(FolderIncludeSnapshot {
                        global_ids: Ids::from([7]),
                        group_ids: Ids::from([-7]),
                        ..Default::default()
                    });
                    let mut catalog = Catalog::default();
                    catalog.insert(7, test_peer(7));
                    if location != "absent" {
                        let mut peer = group(7);
                        peer.archived = location == "archived";
                        catalog.insert(-7, peer);
                    }
                    let source = Direct::default();
                    admit_includes(&source, &mut catalog, &scope).await.unwrap();
                    let selected: Ids = [false, true]
                        .into_iter()
                        .flat_map(|tab| catalog.list(tab, &scope))
                        .map(|d| d.id)
                        .collect();
                    assert_eq!(
                        selected,
                        if excluded { Ids::new() } else { Ids::from([7]) },
                        "per-type include escaped {global} in {location}"
                    );
                    assert!(
                        source.batches.borrow().is_empty(),
                        "ignored include fetched directly"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn fallback_respects_excluded_alternates_and_exact_requests() {
        for id in [-7_i64, -1_000_000_000_007] {
            let archived = Ids::from([id]);
            for key in [
                "EXCLUDE_CHAT_IDS",
                "PRIVATE_EXCLUDE_CHAT_IDS",
                "GROUPS_EXCLUDE_CHAT_IDS",
                "CHANNELS_EXCLUDE_CHAT_IDS",
                "GLOBAL_INCLUDE_CHAT_IDS",
                "GROUPS_INCLUDE_CHAT_IDS",
                "SKIP_MEDIA_CHAT_IDS",
                "PRIORITY_CHAT_IDS",
            ] {
                let store = store().await;
                let source = Script::default();
                let excluded = key.contains("EXCLUDE") || key.contains("INCLUDE");
                let cfg = Config::from_map([("CHAT_IDS", "7"), (key, &id.to_string())]).unwrap();
                for second in [false, true] {
                    let mut scope = cfg.for_account(1).unwrap();
                    scope.normalize_filter_ids(&archived);
                    if !second || !excluded {
                        source.pages.borrow_mut().push_back(Ok(if id == -7 {
                            page(&[7], false)
                        } else {
                            channel_page(7, false)
                        }));
                    }
                    let mut catalog = Catalog::default();
                    catalog.resolve(&scope);
                    catalog
                        .fallback(&source, &store, &scope.chat_ids, &Ids::new(), 10)
                        .await;
                    let seen: Ids = catalog.list(false, &scope).iter().map(|d| d.id).collect();
                    assert_eq!(
                        seen,
                        if excluded {
                            Ids::new()
                        } else {
                            archived.clone()
                        },
                        "alternate admitted through {key}"
                    );
                    assert!(catalog.list(true, &scope).is_empty());
                    if key == "SKIP_MEDIA_CHAT_IDS" {
                        assert!(!scope.should_download_media_for_chat(id));
                    }
                    assert_eq!(Proof::load(&store).await.ids.contains(&7), excluded);
                    assert!(source.pages.borrow().is_empty());
                }
                // The corrected CHAT_IDS entry was found on the page.
                assert_eq!(source.retries.borrow().len(), if excluded { 2 } else { 0 });
                let mut both = Catalog::default();
                let scope = cfg.for_account(1).unwrap();
                both.resolve(&scope);
                both.insert(7, test_peer(7));
                both.insert(id, test_peer(id));
                both.complete_whitelist(&scope.chat_ids);
                assert_eq!(
                    both.list(false, &scope)
                        .iter()
                        .map(|d| d.id)
                        .collect::<Ids>(),
                    Ids::from([7])
                );
            }
            let cfg = Config::from_map([
                ("CHAT_IDS", id.to_string()),
                ("EXCLUDE_CHAT_IDS", id.to_string()),
            ])
            .unwrap();
            let scope = cfg.for_account(1).unwrap();
            let mut exact = Catalog::default();
            exact.resolve(&scope);
            exact.insert(id, test_peer(id));
            exact.complete_whitelist(&scope.chat_ids);
            assert_eq!(exact.list(false, &scope)[0].id, id);
        }
    }

    #[tokio::test]
    async fn active_conflicts_suppress_false_downloads_and_report_ignored_includes() {
        const CHILD: &str = "TA_TEST_ACTIVE_WARNINGS";
        if std::env::var_os(CHILD).is_some() {
            for _ in 0..2 {
                for key in ["GLOBAL_EXCLUDE_CHAT_IDS", "GROUPS_EXCLUDE_CHAT_IDS"] {
                    let cfg = Config::from_map([
                        ("SKIP_MEDIA_CHAT_IDS", "7"),
                        (key, "-7"),
                        ("DOWNLOAD_MEDIA", "true"),
                    ])
                    .unwrap();
                    let mut scope = cfg.for_account(1).unwrap();
                    crate::normalize_capture(&mut scope, &[(-7, "group".into())]);
                }
                let cfg = Config::from_map([
                    ("GROUPS_EXCLUDE_CHAT_IDS", "7"),
                    ("GLOBAL_INCLUDE_CHAT_IDS", "-7"),
                    ("PRIORITY_CHAT_IDS", "7"),
                ])
                .unwrap();
                let mut scope = cfg.for_account(1).unwrap();
                crate::normalize_capture(&mut scope, &[(-7, "group".into())]);
                let cfg = Config::from_map([
                    ("GLOBAL_INCLUDE_CHAT_IDS", "8"),
                    ("GROUPS_INCLUDE_CHAT_IDS", "-7,8"),
                ])
                .unwrap();
                let scope = cfg.for_account(1).unwrap();
                let mut catalog = Catalog::default();
                let mut peer = group(7);
                peer.archived = true;
                catalog.insert(-7, peer);
                catalog.insert(8, test_peer(8));
                admit_includes(&Direct::default(), &mut catalog, &scope)
                    .await
                    .unwrap();
                assert!(catalog.list(true, &scope).is_empty());
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","dialogs::tests::active_conflicts_suppress_false_downloads_and_report_ignored_includes","--nocapture"])
            .env(CHILD,"1").output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        assert_eq!(
            err.matches("1 per-type include").count(),
            2,
            "missing ignored-include count: {err}"
        );
        assert!(
            !err.contains("downloaded"),
            "excluded media reported as downloaded: {err}"
        );
        for message in [
            "1 entry in the exclude lists",
            "1 entry in PRIORITY_CHAT_IDS",
        ] {
            assert_eq!(err.matches(message).count(), 2, "missing {message}: {err}");
        }
        assert!(!err.contains('7') && !err.contains('8'), "{err}");
    }

    #[tokio::test]
    async fn conflicting_filters_warn_on_each_run_without_identifiers() {
        const CHILD: &str = "TA_TEST_CROSS_LIST_WARNINGS";
        if std::env::var_os(CHILD).is_some() {
            let store = store().await;
            let source = Script::default();
            for id in [-7_i64, -1_000_000_000_007] {
                let cfg =
                    Config::from_map([("CHAT_IDS", "7"), ("EXCLUDE_CHAT_IDS", &id.to_string())])
                        .unwrap();
                let scope = cfg.for_account(1).unwrap();
                let db = crate::dialogs::tests::store().await;
                source.pages.borrow_mut().push_back(Ok(if id == -7 {
                    page(&[7], false)
                } else {
                    channel_page(7, false)
                }));
                for _ in 0..2 {
                    let mut catalog = Catalog::default();
                    catalog.resolve(&scope);
                    catalog
                        .fallback(&source, &db, &scope.chat_ids, &Ids::new(), 10)
                        .await;
                }
            }
            for enabled in ["false", "true"] {
                let cfg = Config::from_map([
                    ("SKIP_MEDIA_CHAT_IDS", "7"),
                    ("CHAT_IDS", "-7"),
                    ("SKIP_MEDIA_DELETE_EXISTING", enabled),
                    ("DOWNLOAD_MEDIA", "true"),
                ])
                .unwrap();
                let mut scope = cfg.for_account(1).unwrap();
                crate::normalize_capture(&mut scope, &[(-7, "group".into())]);
                assert!(scope.should_download_media_for_chat(-7));
                let cfg = Config::from_map([
                    ("EXCLUDE_CHAT_IDS", "7"),
                    ("GLOBAL_INCLUDE_CHAT_IDS", "-7"),
                    ("EXCLUDE_DELETE_EXISTING", enabled),
                ])
                .unwrap();
                let mut scope = cfg.for_account(1).unwrap();
                crate::normalize_capture(&mut scope, &[(-7, "group".into())]);
                assert!(scope.should_backup_chat(-7, group(7).kind));
                let cfg =
                    Config::from_map([("CHAT_IDS", "7"), ("SKIP_MEDIA_CHAT_IDS", "-7")]).unwrap();
                let scope = cfg.for_account(1).unwrap();
                let mut catalog = Catalog::default();
                catalog.resolve(&scope);
                source.pages.borrow_mut().push_back(Ok(page(&[7], false)));
                catalog
                    .fallback(&source, &store, &scope.chat_ids, &Ids::new(), 10)
                    .await;
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "dialogs::tests::conflicting_filters_warn_on_each_run_without_identifiers",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        for message in [
            "1 entry in SKIP_MEDIA_CHAT_IDS",
            "1 entry in the exclude lists",
            "may still be downloaded",
            "may still be eligible for backup",
            "auto-corrected 1",
        ] {
            assert_eq!(
                err.matches(message).count(),
                2,
                "missing notice {message}: {err}"
            );
        }
        // Only the first sweep actually saw the excluded group or channel.
        // A dormant user on the next sweep still deserves a warning.
        assert_eq!(
            err.matches("remain unresolvable").count(),
            2,
            "an unobserved exclusion suppressed the warning: {err}"
        );
        assert_eq!(err.matches("in an exclude list").count(), 2, "{err}");
        assert_eq!(err.matches("full ID in CHAT_IDS").count(), 2, "{err}");
        assert!(
            !err.contains('7') && !err.contains("DELETE_EXISTING"),
            "{err}"
        );
    }

    async fn store() -> Store {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        Store { db, account: 1 }
    }

    #[tokio::test]
    async fn an_inaccessible_chunk_is_asked_again_one_peer_at_a_time() {
        let private = || ta_telegram::Error::Rpc {
            code: 400,
            name: "CHANNEL_PRIVATE".into(),
            value: None,
        };
        let mut calls = vec![];
        let (found, failed) = split(&[1, 2, 3], |c: &[i32]| {
            calls.push(c.to_vec());
            let r = if c.contains(&2) {
                Err(private())
            } else {
                Ok(c[0])
            };
            async move { r }
        })
        .await
        .unwrap();
        assert_eq!(found, [1, 3]);
        assert_eq!(failed, [&2]);
        assert_eq!(calls, [vec![1, 2, 3], vec![1], vec![2], vec![3]]);
        // Any other failure still stops discovery.
        let stopped = split(&[1, 2], |_: &[i32]| async {
            ta_telegram::Result::<i32>::Err(ta_telegram::Error::Disconnected)
        })
        .await;
        assert!(matches!(stopped, Err(ta_telegram::Error::Disconnected)));
    }

    #[tokio::test]
    async fn whitelist_suppression_retries_then_clears_direct_successes() {
        let store = store().await;
        let wanted = Ids::from([-2, -1]);
        let source = Script {
            recovered: Ids::from([-2]),
            ..Default::default()
        };
        Proof {
            limit: 20,
            limited: false,
            ids: wanted.clone(),
        }
        .save(&store)
        .await;
        let mut catalog = Catalog::default();
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 10)
            .await;
        assert_eq!(
            source.retries.borrow().as_slice(),
            std::slice::from_ref(&wanted)
        );
        assert_eq!(
            Proof::load(&store).await,
            Proof {
                limit: 20,
                limited: false,
                ids: Ids::from([-1])
            }
        );

        catalog.insert(-1, group(1));
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 10)
            .await;
        assert_eq!(source.retries.borrow().len(), 1);
        assert!(Proof::load(&store).await.ids.is_empty());
    }

    #[tokio::test]
    async fn whitelist_disabled_and_raised_limits_control_the_shared_budget() {
        let store = store().await;
        let wanted = Ids::from([-2, -3]);
        let old = Proof {
            limit: 1,
            limited: false,
            ids: wanted.clone(),
        };
        old.save(&store).await;
        let source = Script::default();
        let mut catalog = Catalog::default();
        for limit in [-1, 0] {
            catalog
                .fallback(&source, &store, &wanted, &Ids::new(), limit)
                .await;
        }
        assert_eq!(Proof::load(&store).await, old);
        assert!(source.retries.borrow().is_empty());

        // Even an unrelated dialog consumes budget. Ignore any excess rows
        // on the final page and never request the advertised next page.
        source
            .pages
            .borrow_mut()
            .extend([Ok(page(&[1], true)), Ok(page(&[2, 3], true))]);
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 2)
            .await;
        assert!(catalog.peers[&-2].archived);
        assert_eq!(catalog.order, [-2]);
        assert_eq!(*source.retries.borrow(), [Ids::from([-3])]);
        assert_eq!(
            Proof::load(&store).await,
            Proof {
                limit: 2,
                limited: true,
                ids: Ids::from([-3])
            }
        );
    }

    #[tokio::test]
    async fn whitelist_new_miss_recovers_suppressed_and_checks_exact_before_bare_matches() {
        let store = store().await;
        Proof {
            limit: 10,
            limited: false,
            ids: Ids::from([-1]),
        }
        .save(&store)
        .await;
        let source = Script::default();
        source
            .pages
            .borrow_mut()
            .extend([Ok(page(&[1, 2], true)), Ok(page(&[], false))]);
        let mut catalog = Catalog::default();
        catalog
            .fallback(&source, &store, &Ids::from([-1, 2]), &Ids::new(), 10)
            .await;
        assert_eq!(catalog.primary, Ids::from([-1, -2]));
        assert_eq!(*source.retries.borrow(), [Ids::from([2])]);
        assert!(Proof::load(&store).await.ids.is_empty());
    }

    fn channel_page(id: i64, more: bool) -> ScanPage {
        let mut raw = vec![0; 8];
        raw.extend(id.to_bytes());
        raw.extend("Room".to_string().to_bytes());
        raw.extend(e::ChatPhoto::Empty.to_bytes());
        raw.extend(1_i32.to_bytes());
        let mut result = page(&[id], more);
        let e::messages::Dialogs::Dialogs(rows) = &mut result.raw else {
            unreachable!()
        };
        let e::Dialog::Dialog(row) = &mut rows.dialogs[0] else {
            unreachable!()
        };
        row.peer = PeerId::channel(id).unwrap().into();
        rows.chats = vec![t::Channel::from_bytes(&raw).unwrap().into()];
        result
    }

    async fn interrupted_sweep(key: &str, value: &str, target: i64, existing: bool, capture: bool) {
        let temp = tempfile::tempdir().unwrap();
        let db = store().await.db;
        let archive = ta_backup::Archive::open(db.clone(), temp.path().join("media"), 71, 1, "A")
            .await
            .unwrap();
        let ta_db::Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        if existing {
            sqlx::query("INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id) VALUES (1,?,'room',?,'Room',0)")
                .bind(target).bind(if target == -7 { "group" } else { "channel" }).execute(pool).await.unwrap();
        }
        let cfg = Config::from_map([
            (key, value),
            ("PRIORITY_CHAT_IDS", "-8"),
            ("CHAT_TYPES", "private,groups,channels"),
        ])
        .unwrap();
        for stopped in [true, false] {
            let store = Store {
                db: db.clone(),
                account: archive.account_id(),
            };
            let mut scope = cfg.for_account(1).unwrap();
            scope.normalize_filter_ids(&store.chat_ids().await.unwrap());
            let mut catalog = Catalog::default();
            catalog.insert(-8, group(8));
            if key == "CHAT_IDS" {
                let source = Script::default();
                source
                    .pages
                    .borrow_mut()
                    .push_back(Ok(channel_page(7, false)));
                catalog
                    .fallback(&source, &store, &scope.chat_ids, &Ids::new(), 10)
                    .await;
                if stopped {
                    assert!(catalog.primary.contains(&target));
                }
            } else {
                let mut dialog = test_peer(target);
                if target < -1_000_000_000_000 {
                    dialog.kind = ChatKind {
                        is_channel: true,
                        ..Default::default()
                    };
                }
                catalog.insert(target, dialog);
            }
            let refused = stopped.then_some((|| ta_telegram::Error::Stopped) as fn() -> _);
            let result =
                crate::tests::run_filter_sweep(&archive, store, scope, catalog, target, refused)
                    .await;
            assert_eq!(result.is_err(), stopped, "{result:?}");
            let row: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM chats WHERE id=?)")
                .bind(target)
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(
                row,
                existing || (!stopped && capture),
                "{key}={value}, interrupted={stopped}"
            );
            let messages: Vec<String> =
                sqlx::query_scalar("SELECT text FROM messages WHERE chat_id=?")
                    .bind(target)
                    .fetch_all(pool)
                    .await
                    .unwrap();
            if !stopped && capture {
                assert_eq!(messages, ["item 1"], "{key}={value}");
            } else {
                assert!(messages.is_empty(), "{key}={value}");
            }
        }
    }

    #[tokio::test]
    async fn interrupted_sweep_archives_the_rediscovered_channel_and_message() {
        interrupted_sweep("CHAT_IDS", "7,-8", -1_000_000_000_007, false, true).await;
    }

    #[tokio::test]
    async fn interrupted_sweep_preserves_global_and_per_type_filters() {
        for (prefix, target) in [
            ("PRIVATE_", 7),
            ("GROUPS_", -7),
            ("CHANNELS_", -1_000_000_000_007),
        ] {
            for scope in ["", prefix] {
                for existing in [false, true] {
                    if existing && target > 0 {
                        continue;
                    }
                    let id = if existing { 7 } else { target };
                    let included = if scope.is_empty() || scope == "GROUPS_" {
                        format!("{id},-8")
                    } else {
                        id.to_string()
                    };
                    interrupted_sweep(
                        &format!("{scope}INCLUDE_CHAT_IDS"),
                        &included,
                        target,
                        existing,
                        true,
                    )
                    .await;
                    interrupted_sweep(
                        &format!("{scope}EXCLUDE_CHAT_IDS"),
                        &id.to_string(),
                        target,
                        existing,
                        false,
                    )
                    .await;
                }
            }
        }
    }

    async fn rediscover_before_archive(limited: bool) {
        let store = store().await;
        let cfg = Config::from_map([("CHAT_IDS", "7")]).unwrap();
        let scope = cfg.for_account(1).unwrap();
        let source = Script::default();
        source
            .pages
            .borrow_mut()
            .extend([Ok(channel_page(7, limited)), Ok(channel_page(7, false))]);
        // The first sweep stopped before it could write a chats row.
        for sweep in 1..=2 {
            let mut catalog = Catalog::default();
            catalog
                .fallback(&source, &store, &scope.chat_ids, &Ids::new(), 1)
                .await;
            let chats: Vec<_> = catalog
                .list(false, &scope)
                .iter()
                .map(|chat| chat.id)
                .collect();
            assert_eq!(
                chats,
                [-1_000_000_000_007],
                "sweep {sweep} lost the unarchived channel"
            );
        }
        assert!(source.pages.borrow().is_empty());
        assert!(Proof::load(&store).await.ids.is_empty());
    }

    #[tokio::test]
    async fn complete_walk_rediscovers_an_unarchived_channel() {
        rediscover_before_archive(false).await;
    }

    #[tokio::test]
    async fn limited_walk_rediscovers_an_unarchived_channel() {
        rediscover_before_archive(true).await;
    }

    #[tokio::test]
    async fn interrupted_walk_forgets_an_old_miss_after_admitting_the_channel() {
        let store = store().await;
        Proof {
            limit: 10,
            limited: false,
            ids: Ids::from([7]),
        }
        .save(&store)
        .await;
        let source = Script::default();
        source.pages.borrow_mut().extend([
            Ok(channel_page(7, true)),
            Err(ta_telegram::Error::Disconnected),
        ]);
        let mut catalog = Catalog::default();
        catalog
            .fallback(&source, &store, &Ids::from([7, 8]), &Ids::new(), 10)
            .await;
        assert!(catalog.primary.contains(&-1_000_000_000_007));
        assert!(
            Proof::load(&store).await.ids.is_empty(),
            "the old proof kept a recovered channel"
        );
    }

    #[tokio::test]
    async fn whitelist_miss_sharing_a_followed_id_requires_an_exact_peer() {
        let store = store().await;
        let cfg =
            Config::from_map([("CHAT_IDS", "2"), ("FOLLOW_CHAT_MIGRATIONS", "true")]).unwrap();
        let scope = cfg.for_account(1).unwrap();
        let followed = Ids::from([-1_000_000_000_002]);
        let source = Script::default();
        source.pages.borrow_mut().push_back(Ok(page(&[2], false)));
        let mut catalog = Catalog {
            followed: followed.clone(),
            ..Default::default()
        };
        // The only dialog is basic group -2. Neither the configured user
        // nor the followed supergroup is available.
        catalog
            .fallback(&source, &store, &scope.chat_ids, &followed, 10)
            .await;
        assert!(catalog.list(false, &scope).is_empty());
        assert!(catalog.list(true, &scope).is_empty());
        assert_eq!(*source.retries.borrow(), [Ids::from([2])]);
        assert_eq!(Proof::load(&store).await.ids, Ids::from([2]));
        assert_eq!(catalog.whitelist_match(-2, &Ids::from([-2])), Some(-2));
    }

    #[tokio::test]
    async fn whitelist_followed_only_misses_never_gain_suppression() {
        let store = store().await;
        let wanted = Ids::from([-1]);
        let followed = Ids::from([-1_000_000_000_002]);
        let source = Script::default();
        source
            .pages
            .borrow_mut()
            .extend([Ok(page(&[], false)), Ok(page(&[2], false))]);
        for _ in 0..2 {
            let mut catalog = Catalog::default();
            catalog
                .fallback(&source, &store, &wanted, &followed, 10)
                .await;
            assert!(catalog.peers.is_empty());
            assert_eq!(Proof::load(&store).await.ids, wanted);
        }
        assert!(source.pages.borrow().is_empty());
    }

    #[tokio::test]
    async fn whitelist_interruption_keeps_partial_pages_and_only_old_proof() {
        let store = store().await;
        for error in [
            ta_telegram::Error::Flood {
                seconds: 8,
                premium: true,
            },
            ta_telegram::Error::Disconnected,
        ] {
            Proof {
                limit: 20,
                limited: false,
                ids: Ids::from([-1, -2, -4]),
            }
            .save(&store)
            .await;
            let source = Script::default();
            source
                .pages
                .borrow_mut()
                .extend([Ok(page(&[1], true)), Err(error)]);
            let mut catalog = Catalog::default();
            catalog
                .fallback(&source, &store, &Ids::from([-1, -2, -3]), &Ids::new(), 10)
                .await;
            assert_eq!(catalog.order, [-1]);
            assert_eq!(*source.retries.borrow(), [Ids::from([-2, -3])]);
            assert_eq!(
                Proof::load(&store).await,
                Proof {
                    limit: 20,
                    limited: false,
                    ids: Ids::from([-2])
                }
            );
        }
    }

    #[tokio::test]
    async fn whitelist_interrupted_larger_scan_cannot_reinstate_a_stale_bound() {
        let store = store().await;
        let wanted = Ids::from([-2]);
        Proof {
            limit: 5,
            limited: false,
            ids: wanted.clone(),
        }
        .save(&store)
        .await;
        let source = Script::default();
        source
            .pages
            .borrow_mut()
            .extend([Err(ta_telegram::Error::Disconnected), Ok(page(&[2], false))]);
        let mut catalog = Catalog::default();
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 10)
            .await;
        assert!(Proof::load(&store).await.ids.is_empty());
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 5)
            .await;
        assert_eq!(catalog.order, [-2]);
    }

    #[tokio::test]
    async fn exact_peers_on_later_pages_or_retry_are_both_archived() {
        let cfg = Config::from_map([("CHAT_IDS", "7,-7")]).unwrap();
        let scope = cfg.for_account(1).unwrap();
        for (first, later) in [(-7, 7), (7, -7)] {
            for retry in [false, true] {
                let mut catalog = Catalog::default();
                catalog.insert(first, test_peer(first));
                let mut source = Script::default();
                source.pages.borrow_mut().push_back(Ok(page(&[19], true)));
                if retry {
                    source.pages.borrow_mut().push_back(Ok(page(&[], false)));
                    source.recovered.insert(later);
                } else {
                    source.pages.borrow_mut().push_back(Ok(if later > 0 {
                        user_page(later, true)
                    } else {
                        page(&[-later], true)
                    }));
                }
                catalog
                    .fallback(&source, &store().await, &scope.chat_ids, &Ids::new(), 10)
                    .await;
                let archived: Ids = catalog
                    .list(false, &scope)
                    .iter()
                    .map(|chat| chat.id)
                    .collect();
                assert_eq!(
                    archived, scope.chat_ids,
                    "a configured peer disappeared before discovery"
                );
                assert!(source.pages.borrow().is_empty());
                assert_eq!(source.retries.borrow().len(), usize::from(retry));
            }
        }
    }

    #[tokio::test]
    async fn duplicate_alias_requires_one_complete_walk_and_retries_each_sweep() {
        let channel = -1_000_000_000_007;
        for (present, missing) in [(-7, 7), (7, -7), (channel, 7), (7, channel)] {
            let store = store().await;
            let source = Script::default();
            source
                .pages
                .borrow_mut()
                .extend([Ok(page(&[19], true)), Ok(page(&[], false))]);
            let pair = format!("{present},{missing}");
            let cfg = Config::from_map([("CHAT_IDS", pair.as_str())]).unwrap();
            for second in [false, true] {
                let mut scope = cfg.for_account(1).unwrap();
                if second {
                    scope.normalize_filter_ids(&Ids::from([present]));
                }
                let mut catalog = Catalog::default();
                catalog.insert(present, test_peer(present));
                catalog
                    .fallback(&source, &store, &scope.chat_ids, &Ids::new(), 10)
                    .await;
                assert!(
                    source.pages.borrow().is_empty(),
                    "alias skipped the first full walk"
                );
                assert_eq!(Proof::load(&store).await.ids, Ids::from([missing]));
                assert_eq!(catalog.primary, Ids::from([present]));
            }
            assert_eq!(
                *source.retries.borrow(),
                [Ids::from([missing]), Ids::from([missing])]
            );
        }
    }

    #[tokio::test]
    async fn a_limited_walk_retries_without_rescanning_until_the_limit_increases() {
        let store = store().await;
        let wanted = Ids::from([-7, 7]);
        let source = Script::default();
        source.pages.borrow_mut().extend([
            Ok(page(&[19], true)),
            Ok(page(&[19], true)),
            Ok(user_page(7, false)),
        ]);
        for _ in 0..2 {
            let mut catalog = Catalog::default();
            catalog.insert(-7, group(7));
            catalog
                .fallback(&source, &store, &wanted, &Ids::new(), 1)
                .await;
            assert_eq!(
                source.pages.borrow().len(),
                2,
                "the same limit started another dialog walk"
            );
        }
        assert_eq!(*source.retries.borrow(), [Ids::from([7]), Ids::from([7])]);
        assert_eq!(
            Proof::load(&store).await,
            Proof {
                limit: 1,
                limited: true,
                ids: Ids::from([7])
            }
        );

        let mut catalog = Catalog::default();
        catalog.insert(-7, group(7));
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 2)
            .await;
        assert!(source.pages.borrow().is_empty());
        assert!(catalog.peers.contains_key(&7));
        assert_eq!(catalog.primary, wanted);
        assert!(Proof::load(&store).await.ids.is_empty());
    }

    #[tokio::test]
    async fn a_failed_walk_does_not_suppress_the_user_at_the_same_limit() {
        let store = store().await;
        let wanted = Ids::from([-7, 7]);
        let source = Script::default();
        source.pages.borrow_mut().extend([
            Err(ta_telegram::Error::Disconnected),
            Ok(user_page(7, false)),
        ]);
        let mut catalog = Catalog::default();
        catalog.insert(-7, group(7));
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 1)
            .await;
        assert!(Proof::load(&store).await.ids.is_empty());
        catalog
            .fallback(&source, &store, &wanted, &Ids::new(), 1)
            .await;
        assert_eq!(catalog.primary, wanted);
        assert!(catalog.peers.contains_key(&7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_on_the_first_page_does_not_hide_a_user_timeout() {
        let mut catalog = Catalog::default();
        let source = Script {
            delay: Duration::from_secs(200),
            ..Default::default()
        };
        source
            .pages
            .borrow_mut()
            .extend([Ok(page(&[7], true)), Ok(user_page(7, false))]);
        assert!(
            catalog
                .bounded_scan(&source, &Ids::from([-7, 7]), &Ids::new(), 10)
                .await
                .is_none(),
            "group prematurely ended the walk before the user page timed out"
        );
        assert_eq!(catalog.order, [-7]);
    }

    #[tokio::test]
    async fn a_third_peer_with_the_same_number_is_never_admitted() {
        let cfg = Config::from_map([("CHAT_IDS", "7,-7")]).unwrap();
        let scope = cfg.for_account(1).unwrap();
        let mut catalog = Catalog::default();
        let channel = -1_000_000_000_007;
        catalog.insert(channel, test_peer(channel));
        catalog.insert(-7, group(7));
        let source = Script::default();
        source.pages.borrow_mut().push_back(Ok(page(&[], false)));
        catalog
            .fallback(&source, &store().await, &scope.chat_ids, &Ids::new(), 10)
            .await;
        let admitted: Ids = catalog
            .list(false, &scope)
            .iter()
            .map(|chat| chat.id)
            .collect();
        assert_eq!(admitted, Ids::from([-7]));
        assert!(catalog.list(true, &scope).is_empty());

        let mut scope = cfg.for_account(1).unwrap();
        scope.normalize_filter_ids(&Ids::from([channel]));
        let mut only_channel = Catalog::default();
        only_channel.insert(channel, test_peer(channel));
        source.pages.borrow_mut().push_back(Ok(page(&[], false)));
        only_channel
            .fallback(&source, &store().await, &scope.chat_ids, &Ids::new(), 10)
            .await;
        assert!(
            only_channel.list(false, &scope).is_empty(),
            "a third peer replaced both configured ids"
        );
    }

    #[tokio::test]
    async fn whitelist_counts_each_missing_peer_once_on_every_sweep() {
        const CHILD: &str = "TA_TEST_MISSING_PEER_COUNTS";
        if let Ok(mode) = std::env::var(CHILD) {
            let store = store().await;
            let source = Script::default();
            let first = if mode == "limited" {
                page(&[19], true)
            } else {
                page(&[], false)
            };
            source.pages.borrow_mut().push_back(Ok(first));
            let wanted = if mode == "alone" {
                Ids::from([-7, 7])
            } else {
                Ids::from([-7, 7, 123456789])
            };
            let limit = match mode.as_str() {
                "disabled" => 0,
                "limited" => 1,
                _ => 10,
            };
            for _ in 0..2 {
                let mut catalog = Catalog::default();
                catalog.insert(-7, group(7));
                catalog
                    .fallback(&source, &store, &wanted, &Ids::new(), limit)
                    .await;
            }
            return;
        }
        for mode in ["enabled", "disabled", "alone", "limited"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dialogs::tests::whitelist_counts_each_missing_peer_once_on_every_sweep",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{err}");
            let reports: Vec<_> = err.lines().filter(|s| s.starts_with("Whitelist")).collect();
            let each = if mode == "alone" { 1 } else { 2 };
            assert_eq!(
                reports.len(),
                2 * each,
                "one count per reason per sweep: {err}"
            );
            for sweep in reports.chunks(each) {
                for line in sweep {
                    assert_eq!(
                        line.contains("dialog scan disabled"),
                        mode == "disabled",
                        "{line}"
                    );
                    // Also on the second sweep, which does not scan again.
                    assert_eq!(
                        line.contains("raise WHITELIST_RESOLVE_DIALOG_LIMIT"),
                        mode == "limited",
                        "{mode}: {line}"
                    );
                }
                assert!(
                    sweep.iter().all(|line| !line.contains('7')
                        && !line.contains("123456789")
                        && line.contains("CHAT_IDS")),
                    "{err}"
                );
                assert!(
                    sweep
                        .iter()
                        .any(|line| line.contains("1 configured chat was not found")
                            && line.contains("same number")),
                    "{err}"
                );
                assert_eq!(
                    sweep.iter().any(|line| line.contains(
                        "1 configured chat(s) remain unresolvable and were skipped this run"
                    )),
                    mode != "alone",
                    "{err}"
                );
            }
        }
    }

    #[tokio::test]
    async fn whitelist_duplicate_forms_do_not_count_as_misses() {
        let store = store().await;
        let source = Script::default();
        let mut catalog = Catalog::default();
        let user = 123456789;
        let channel = -1001234567890;
        let mut private = group(user);
        private.peer = PeerId::user(user).unwrap().to_ambient_ref();
        private.kind = ChatKind {
            is_user: true,
            ..Default::default()
        };
        catalog.insert(user, private);
        let mut room = group(1234567890);
        room.peer = PeerId::channel(1234567890).unwrap().to_ambient_ref();
        catalog.insert(channel, room);
        let mut wanted = Ids::from([user, -user, channel, 1234567890]);
        for missing in [false, true] {
            if missing {
                wanted.insert(987654321);
            }
            source.pages.borrow_mut().push_back(Ok(page(&[], false)));
            catalog
                .fallback(&source, &store, &wanted, &Ids::new(), 1000)
                .await;
            let unresolved = catalog
                .primary
                .iter()
                .filter(|id| !catalog.peers.contains_key(id))
                .count();
            assert_eq!(
                unresolved,
                usize::from(missing),
                "duplicate forms counted as unresolved"
            );
            let mut ids = Ids::from([-user, 1234567890]);
            if missing {
                ids.insert(987654321);
            }
            assert_eq!(
                Proof::load(&store).await,
                Proof {
                    limit: 1000,
                    limited: false,
                    ids,
                }
            );
        }

        // A third, unconfigured peer sharing the bare ID is never selected.
        let mut other = Catalog::default();
        other.insert(-user, group(user));
        let collision = Ids::from([user, -1000000000000 - user]);
        other.complete_whitelist(&collision);
        assert_eq!(other.primary, collision);
    }

    #[tokio::test]
    async fn whitelist_limit_advice_needs_a_scan_that_stopped_at_the_limit() {
        const CHILD: &str = "TA_TEST_SCAN_MORE";
        if let Ok(more) = std::env::var(CHILD) {
            let source = Script::default();
            source
                .pages
                .borrow_mut()
                .push_back(Ok(page(&[1], more == "yes")));
            Catalog::default()
                .fallback(&source, &store().await, &Ids::from([-2]), &Ids::new(), 1)
                .await;
            return;
        }
        for more in ["no", "yes"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dialogs::tests::whitelist_limit_advice_needs_a_scan_that_stopped_at_the_limit",
                    "--nocapture",
                ])
                .env(CHILD, more)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && err.contains("Check CHAT_IDS"),
                "{err}"
            );
            assert_eq!(
                err.contains("raise WHITELIST_RESOLVE_DIALOG_LIMIT"),
                more == "yes",
                "{err}"
            );
        }
    }

    #[test]
    fn whitelist_exact_match_never_releases_an_ambiguous_bare_id() {
        let mut catalog = Catalog::default();
        catalog.insert(-1, group(1));
        let wanted = Ids::from([-1, 1]);
        assert_eq!(catalog.whitelist_match(-1, &wanted), Some(-1));
        assert_eq!(catalog.whitelist_match(1, &wanted), None);
    }

    #[tokio::test(start_paused = true)]
    async fn whitelist_deadline_spans_all_pages_and_preserves_partial_matches() {
        let source = Script {
            delay: Duration::from_secs(200),
            ..Default::default()
        };
        source
            .pages
            .borrow_mut()
            .extend([Ok(page(&[1], true)), Ok(page(&[2], false))]);
        let mut catalog = Catalog::default();
        let start = tokio::time::Instant::now();
        assert!(
            catalog
                .bounded_scan(&source, &Ids::from([-1, -2]), &Ids::new(), 10)
                .await
                .is_none()
        );
        assert_eq!(start.elapsed(), Duration::from_secs(300));
        assert_eq!(catalog.order, [-1]);
    }

    #[test]
    fn folder_include_is_explicit_priority_wins_and_regular_precedes_archive() {
        let base = Config::from_map([
            ("INCLUDE_FOLDER_IDS", "9"),
            ("PRIORITY_CHAT_IDS", "-2"),
            ("EXCLUDE_CHAT_IDS", "-3"),
        ])
        .unwrap();
        let config = base.for_account(1).unwrap();
        let mut catalog = Catalog::default();
        let rule = Rule::new(
            t::DialogFilter {
                contacts: false,
                non_contacts: false,
                groups: true,
                broadcasts: false,
                bots: false,
                exclude_muted: false,
                exclude_read: false,
                exclude_archived: true,
                title_noanimate: false,
                id: 9,
                title: t::TextWithEntities {
                    text: "Rooms".into(),
                    entities: vec![],
                }
                .into(),
                emoticon: Some("🚪".into()),
                color: None,
                pinned_peers: vec![
                    t::InputPeerChat { chat_id: 1 }.into(),
                    e::InputPeer::PeerSelf,
                ],
                include_peers: vec![
                    t::InputPeerChat { chat_id: 2 }.into(),
                    t::InputPeerChat { chat_id: 3 }.into(),
                ],
                exclude_peers: vec![t::InputPeerChat { chat_id: 1 }.into()],
            }
            .into(),
            7,
        )
        .unwrap();
        assert_eq!(rule.emoticon.as_deref(), Some("🚪"));
        assert!(rule.matches(-1, "group", true, false, false));
        assert!(rule.matches(-4, "group", false, false, false));
        assert!(!rule.matches(-4, "group", true, false, false));
        catalog.rules.push(rule);
        catalog.resolve(&config);
        assert_eq!(
            config.folder_snapshot().global_ids,
            Ids::from([7, -1, -2, -3])
        );
        let dialogs = [dialog(1), dialog(2), dialog(3), dialog(4)];
        let chats = [chat(1), chat(2), chat(3), chat(4)];
        let mut budget = 8;
        for tab in [Tab::Main, Tab::Archived] {
            catalog
                .collect(
                    DialogPage {
                        dialogs: &dialogs,
                        messages: &[],
                        users: &[],
                        chats: &chats,
                    },
                    Some((tab, &config)),
                    None,
                    &mut budget,
                )
                .unwrap();
            // The regular list alone puts no chat in both.
            assert_eq!(catalog.in_both_lists.is_empty(), tab == Tab::Main);
        }
        assert_eq!(budget, 0);
        // An excluded chat is in neither list.
        assert_eq!(catalog.in_both_lists, Ids::from([-1, -2, -4]));
        let mut whitelist = Catalog::default();
        for folder in [None, Some(1)] {
            let mut found = dialog(1);
            if let e::Dialog::Dialog(d) = &mut found {
                d.folder_id = folder;
            }
            let page = DialogPage {
                dialogs: &[found],
                messages: &[],
                users: &[],
                chats: &chats,
            };
            whitelist.collect(page, None, None, &mut 1).unwrap();
        }
        assert!(whitelist.in_both_lists.is_empty());
        assert_eq!(
            catalog
                .list(false, &config)
                .iter()
                .map(|u| u.id)
                .collect::<Vec<_>>(),
            [-2, -1]
        );
        assert!(catalog.list(true, &config).is_empty());
    }

    #[test]
    fn direct_mode_keeps_archived_matches_and_rejects_ambiguous_bare_ids() {
        let base = Config::from_map([
            ("CHAT_IDS", "1,2,-3"),
            ("EXCLUDE_CHAT_IDS", "-1,-3"),
            ("CHAT_TYPES", "private"),
        ])
        .unwrap();
        let config = base.for_account(1).unwrap();
        let mut catalog = Catalog::default();
        for id in 1..=3 {
            let mut group =
                Dialog::entity(&PeerId::chat(id).unwrap().into(), &[], &[chat(id)]).unwrap();
            group.archived = true;
            catalog.insert(-id, group);
        }
        let mut channel =
            Dialog::entity(&PeerId::chat(2).unwrap().into(), &[], &[chat(2)]).unwrap();
        channel.peer = PeerId::channel(2).unwrap().to_ambient_ref();
        catalog.insert(-1_000_000_000_002, channel);
        catalog.complete_whitelist(&config.chat_ids);
        let selected: Ids = catalog.list(false, &config).iter().map(|u| u.id).collect();
        assert_eq!(selected, Ids::from([-1, -3]));
        assert!(catalog.list(true, &config).is_empty());
        assert!(catalog.primary.contains(&2));
    }

    #[test]
    fn bot_contact_and_archive_rules_are_distinct() {
        let rule = Rule {
            contacts: true,
            exclude_archived: true,
            ..Default::default()
        };
        assert!(!rule.matches(1, "private", false, true, true));
        assert!(rule.matches(2, "private", false, false, true));
        assert!(!rule.matches(3, "private", true, false, true));
        assert!(!rule.matches(4, "private", false, false, false));
    }
}
