use super::*;
use crate::tl::{
    Identifiable, Serializable,
    enums::{Message, Peer},
    functions::updates::GetDifference,
};
use grammers_session::{
    BoxFuture,
    storages::{MemorySession, erase},
    types::{ChannelKind, PeerAuth},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::Duration,
};

/// Private chats and basic groups share this position in the tests.
const ACCOUNT: i64 = 0;
type Answer = Result<Vec<u8>, InvocationError>;

fn message(chat: i64, id: i32) -> Message {
    let peer_id: Peer = if chat == ACCOUNT {
        types::PeerUser { user_id: 9 }.into()
    } else {
        types::PeerChannel { channel_id: chat }.into()
    };
    types::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id,
        from_id: None,
        peer_id,
        saved_peer_id: None,
        reply_to: None,
        date: 1,
        action: tl::enums::MessageAction::Empty,
        reactions: None,
        ttl_period: None,
    }
    .into()
}

/// The message whose ID is its position.
fn new(chat: i64, pts: i32) -> Update {
    let message = message(chat, pts);
    if chat == ACCOUNT {
        types::UpdateNewMessage {
            message,
            pts,
            pts_count: 1,
        }
        .into()
    } else {
        types::UpdateNewChannelMessage {
            message,
            pts,
            pts_count: 1,
        }
        .into()
    }
}

fn too_long(channel_id: i64, pts: Option<i32>) -> Update {
    types::UpdateChannelTooLong { channel_id, pts }.into()
}

fn ids(batch: &UpdateAndPeers) -> Vec<(i64, i32)> {
    batch
        .0
        .iter()
        .map(|(update, _)| match update {
            Update::NewMessage(u) => (ACCOUNT, u.message.id()),
            Update::NewChannelMessage(u) => (channel(update).unwrap(), u.message.id()),
            other => panic!("unexpected update: {other:?}"),
        })
        .collect()
}

/// A server with one counter for the account and one for each channel.
#[derive(Default)]
struct World {
    pts: BTreeMap<i64, i32>,
    asked: Vec<(i64, i32)>,
    timeout: Option<i32>,
    /// Answer the next channel request with "too long".
    long: bool,
    fail: BTreeMap<i64, (i32, &'static str)>,
    random: Option<Random>,
    push: Option<mpsc::Sender<UpdatesLike>>,
}

/// Pushes and failures at every place where they can happen.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % limit
    }
}

impl World {
    fn post(&mut self, chat: i64) -> Update {
        let pts = self.pts.get_mut(&chat).unwrap();
        *pts += 1;
        new(chat, *pts)
    }

    fn send(&self, updates: Vec<Update>) {
        let sent = self.push.as_ref().unwrap();
        sent.try_send(envelope(updates, vec![], vec![])).unwrap();
    }

    /// A few posts of a random kind.
    fn stir(&mut self) {
        let Some(mut random) = self.random.take() else {
            return;
        };
        let chats: Vec<_> = self.pts.keys().copied().collect();
        for _ in 0..random.below(4) {
            let chat = chats[random.below(chats.len() as u64) as usize];
            let mut updates: Vec<_> = (0..=random.below(2)).map(|_| self.post(chat)).collect();
            match random.below(8) {
                0 if chat != ACCOUNT => {
                    let newest = self.pts[&chat];
                    updates.insert(0, too_long(chat, Some(newest)));
                }
                // Only the notice arrives.
                1 if chat != ACCOUNT => {
                    updates = vec![too_long(chat, Some(self.pts[&chat]))];
                }
                2 => updates.push(self.post(ACCOUNT)),
                3 => self
                    .push
                    .as_ref()
                    .unwrap()
                    .try_send(UpdatesLike::ConnectionClosed)
                    .unwrap(),
                _ => {}
            }
            self.send(updates);
        }
        self.random = Some(random);
    }

    fn difference(&mut self, from: i32) -> Difference {
        self.asked.push((ACCOUNT, from));
        let pts = self.pts[&ACCOUNT];
        // Real Telegram names a changed channel, and can add its newest post.
        let mut other_updates = Vec::new();
        for (&chat, &pts) in self.pts.iter().filter(|(chat, _)| **chat != ACCOUNT) {
            other_updates.push(too_long(chat, Some(pts)));
            other_updates.push(new(chat, pts));
        }
        types::updates::Difference {
            new_messages: (from + 1..=pts).map(|id| message(ACCOUNT, id)).collect(),
            new_encrypted_messages: vec![],
            other_updates,
            chats: vec![],
            users: vec![],
            state: types::updates::State {
                pts,
                qts: 0,
                date: 1,
                seq: 0,
                unread_count: 0,
            }
            .into(),
        }
        .into()
    }

    fn channel_difference(&mut self, chat: i64, from: i32) -> Result<ChannelDifference, Failed> {
        self.asked.push((chat, from));
        if let Some((code, name)) = self.fail.remove(&chat) {
            return Err(Failed(code, name));
        }
        if let Some(random) = &mut self.random
            && random.below(6) == 0
        {
            return Err(match random.below(2) {
                0 => Failed(500, "INTERNAL"),
                _ => Failed(400, "PERSISTENT_TIMESTAMP_OUTDATED"),
            });
        }
        let newest = self.pts[&chat];
        let timeout = self.timeout;
        if mem::take(&mut self.long) {
            return Ok(long_answer(chat, newest, timeout));
        }
        if from >= newest {
            return Ok(types::updates::ChannelDifferenceEmpty {
                r#final: true,
                pts: newest,
                timeout,
            }
            .into());
        }
        // At most two messages in one answer.
        let pts = newest.min(from + 2);
        Ok(types::updates::ChannelDifference {
            r#final: pts == newest,
            pts,
            timeout,
            new_messages: (from + 1..=pts).map(|id| message(chat, id)).collect(),
            other_updates: vec![],
            chats: vec![],
            users: vec![],
        }
        .into())
    }
}

struct Failed(i32, &'static str);

fn long_answer(chat: i64, pts: i32, timeout: Option<i32>) -> ChannelDifference {
    let dialog = types::Dialog {
        pinned: false,
        unread_mark: false,
        view_forum_as_messages: false,
        peer: types::PeerChannel { channel_id: chat }.into(),
        top_message: pts,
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
        pts: Some(pts),
        draft: None,
        folder_id: None,
        ttl_period: None,
    };
    types::updates::ChannelDifferenceTooLong {
        r#final: true,
        timeout,
        dialog: dialog.into(),
        messages: vec![],
        chats: vec![],
        users: vec![],
    }
    .into()
}

#[derive(Clone)]
struct Server(Arc<Mutex<World>>);

impl Wire for Server {
    fn send(&self, _: i32, body: Vec<u8>) -> BoxFuture<'_, Answer> {
        let mut world = self.0.lock().unwrap();
        // Posts that the answer covers, and posts that come after it.
        world.stir();
        let id = u32::from_le_bytes(body[..4].try_into().unwrap());
        let answer = if id == GetDifference::CONSTRUCTOR_ID {
            let request = GetDifference::from_bytes(&body[4..]).unwrap();
            Ok(world.difference(request.pts).to_bytes())
        } else {
            assert_eq!(id, GetChannelDifference::CONSTRUCTOR_ID);
            let request = GetChannelDifference::from_bytes(&body[4..]).unwrap();
            let tl::enums::InputChannel::Channel(channel) = request.channel else {
                panic!("a channel request names a channel");
            };
            assert_eq!(channel.access_hash, channel.channel_id * 100);
            assert_eq!(request.limit, 100);
            world
                .channel_difference(channel.channel_id, request.pts)
                .map(|answer| answer.to_bytes())
                .map_err(|Failed(error_code, name)| {
                    let error_message = name.into();
                    InvocationError::Rpc(
                        types::RpcError {
                            error_code,
                            error_message,
                        }
                        .into(),
                    )
                })
        };
        world.stir();
        Box::pin(async move {
            tokio::task::yield_now().await;
            answer
        })
    }
}

/// A receiver that stored `saved`, and the server's `newest`, by chat.
async fn start(chats: &[(i64, i32, i32)]) -> (UpdatesReceiver, Arc<Mutex<World>>) {
    let session = erase(Arc::new(MemorySession::default()));
    let (tx, rx) = mpsc::channel(10_000);
    let mut state = UpdatesState {
        date: 1,
        ..Default::default()
    };
    let mut world = World {
        push: Some(tx),
        ..Default::default()
    };
    for &(id, pts, newest) in chats {
        world.pts.insert(id, newest);
        if id == ACCOUNT {
            state.pts = pts;
            continue;
        }
        state.channels.push(ChannelState { id, pts });
        let peer = PeerInfo::Channel {
            id,
            auth: Some(PeerAuth::from_hash(id * 100)),
            kind: Some(ChannelKind::Megagroup),
        };
        session.cache_peer(peer).await.unwrap();
    }
    session
        .set_update_state(UpdateState::All(state))
        .await
        .unwrap();
    let world = Arc::new(Mutex::new(world));
    let config = UpdatesConfiguration { catch_up: true };
    let receiver = UpdatesReceiver::create(Server(world.clone()), session, rx, config).await;
    (receiver.unwrap(), world)
}

/// Every message until nothing comes for this long.
async fn drain(receiver: &mut UpdatesReceiver, quiet: u64) -> Vec<(i64, i32)> {
    let mut all = Vec::new();
    let start = std::time::Instant::now();
    while let Ok(batch) = tokio::time::timeout(Duration::from_millis(quiet), receiver.next()).await
    {
        assert!(start.elapsed().as_secs() < 10, "batches keep coming");
        all.extend(ids(&batch.unwrap()));
    }
    all
}

#[tokio::test]
async fn too_long_starts_at_the_stored_position() {
    let (mut receiver, world) = start(&[(1, 10, 10), (2, 10, 10)]).await;
    drain(&mut receiver, 50).await;
    let asked = || mem::take(&mut world.lock().unwrap().asked);
    asked();
    // Pushed, with and without the newest position, and in a short envelope.
    for pts in [Some(12), None] {
        for short in [false, true] {
            let first = {
                let mut world = world.lock().unwrap();
                world.post(1);
                world.post(1);
                let newest = pts.map(|_| world.pts[&1]);
                if short {
                    let short = types::UpdateShort {
                        update: too_long(1, newest),
                        date: 1,
                    };
                    let push = world.push.as_ref().unwrap();
                    push.try_send(UpdatesLike::Updates(short.into())).unwrap();
                } else {
                    world.send(vec![too_long(1, newest)]);
                }
                world.pts[&1] - 1
            };
            assert_eq!(
                drain(&mut receiver, 50).await,
                [(1, first), (1, first + 1)],
                "{pts:?} {short}"
            );
            assert_eq!(asked(), [(1, first - 1)]);
        }
    }
    // A channel without a stored position starts at the one in the update.
    let peer = PeerInfo::Channel {
        id: 3,
        auth: Some(PeerAuth::from_hash(300)),
        kind: None,
    };
    receiver.session.cache_peer(peer).await.unwrap();
    world.lock().unwrap().pts.insert(3, 70);
    world.lock().unwrap().send(vec![too_long(3, Some(68))]);
    assert_eq!(drain(&mut receiver, 50).await, [(3, 69), (3, 70)]);
    assert_eq!(asked(), [(3, 68)]);
}

#[tokio::test]
async fn a_reconnect_brings_each_missed_channel_message_once() {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 10), (2, 20, 20)]).await;
    drain(&mut receiver, 50).await;
    {
        let mut world = world.lock().unwrap();
        world.asked.clear();
        for chat in [ACCOUNT, 1, 1, 2] {
            world.post(chat);
        }
        let push = world.push.as_ref().unwrap();
        push.try_send(UpdatesLike::ConnectionClosed).unwrap();
    }
    let got = drain(&mut receiver, 50).await;
    assert_eq!(got, [(ACCOUNT, 6), (1, 11), (1, 12), (2, 21)]);
    let asked = world.lock().unwrap().asked.clone();
    assert_eq!(asked, [(ACCOUNT, 5), (1, 10), (2, 20)]);
}

#[tokio::test]
async fn an_idle_channel_is_not_asked_again_at_the_servers_timeout() {
    let (mut receiver, world) = start(&[(1, 10, 10), (2, 10, 12)]).await;
    world.lock().unwrap().timeout = Some(1);
    assert_eq!(drain(&mut receiver, 1800).await, [(2, 11), (2, 12)]);
    assert_eq!(world.lock().unwrap().asked, [(1, 10), (2, 10)]);
    {
        let mut world = world.lock().unwrap();
        world.asked.clear();
        world.long = true;
        world.pts.insert(1, 900);
        world.send(vec![too_long(1, Some(900))]);
    }
    assert_eq!(drain(&mut receiver, 1800).await, []);
    assert_eq!(world.lock().unwrap().asked, [(1, 10)]);
}

#[tokio::test]
async fn private_messages_pass_between_two_channel_differences() {
    let chats: Vec<_> = (1..=50).map(|id| (id, 10, 11)).collect();
    let (mut receiver, world) = start(&chats).await;
    assert_eq!(ids(&receiver.next().await.unwrap()), [(1, 11)]);
    world.lock().unwrap().pts.insert(ACCOUNT, 100);
    for n in 0..5 {
        let asked = {
            let mut world = world.lock().unwrap();
            let post = world.post(ACCOUNT);
            world.send(vec![post]);
            world.asked.len()
        };
        assert_eq!(ids(&receiver.next().await.unwrap()), [(ACCOUNT, 101 + n)]);
        assert_eq!(world.lock().unwrap().asked.len(), asked, "no request first");
        assert_eq!(ids(&receiver.next().await.unwrap()).len(), 1);
    }
    // A stream without an end still lets a difference through.
    {
        let mut world = world.lock().unwrap();
        for _ in 0..2 * LIVE_RUN {
            let post = world.post(ACCOUNT);
            world.send(vec![post]);
        }
    }
    let mut live = 0;
    while ids(&receiver.next().await.unwrap())[0].0 == ACCOUNT {
        live += 1;
    }
    assert_eq!(live, LIVE_RUN);
}

#[tokio::test]
async fn an_update_of_a_waiting_channel_comes_once_and_survives_an_error() {
    for (error, asked) in [
        (None, vec![(1, 10), (2, 10)]),
        // The held message shows the gap, and that asks again.
        (Some((500, "INTERNAL")), vec![(1, 10), (2, 10), (1, 10)]),
    ] {
        let (mut receiver, world) = start(&[(1, 10, 11), (2, 10, 10)]).await;
        {
            let mut world = world.lock().unwrap();
            let post = world.post(1);
            world.send(vec![post]);
            world.fail.extend(error.map(|error| (1, error)));
        }
        assert_eq!(drain(&mut receiver, 1500).await, [(1, 11), (1, 12)]);
        assert_eq!(world.lock().unwrap().asked, asked);
    }
    // The channel turned private: its position goes, the live message stays.
    let (mut receiver, world) = start(&[(1, 10, 11), (2, 10, 10)]).await;
    {
        let mut world = world.lock().unwrap();
        let post = world.post(1);
        world.send(vec![post]);
        world.fail.insert(1, (400, "CHANNEL_PRIVATE"));
    }
    assert_eq!(drain(&mut receiver, 50).await, [(1, 12)]);
}

#[tokio::test]
async fn a_channel_without_its_hash_is_dropped_without_a_request() {
    let (mut receiver, world) = start(&[(1, 10, 10)]).await;
    receiver.boxes = MessageBoxes::load(UpdatesState {
        channels: vec![ChannelState { id: 7, pts: 3 }],
        ..Default::default()
    });
    assert_eq!(drain(&mut receiver, 50).await, []);
    assert!(receiver.known().is_empty());
    assert!(world.lock().unwrap().asked.is_empty());
}

/// Posts come at every possible moment, answers are cut into parts, requests
/// fail, and the connection closes. Each message still comes exactly once and
/// in order, and a saved position never covers one that did not come yet.
async fn play(seed: u64) {
    let chats: Vec<_> = std::iter::once((ACCOUNT, 100, 102))
        .chain((1..=6).map(|id| (id, 10, 10 + id as i32 % 4)))
        .collect();
    let (mut receiver, world) = start(&chats).await;
    let mut seen: BTreeMap<i64, i32> = chats.iter().map(|c| (c.0, c.1)).collect();
    world.lock().unwrap().random = Some(Random(seed));
    for round in 0.. {
        if round < 60 {
            world.lock().unwrap().stir();
        } else if round == 60 {
            // End with one last message in each chat, without failures.
            let mut world = world.lock().unwrap();
            world.random = None;
            for (chat, ..) in &chats {
                let post = world.post(*chat);
                world.send(vec![post]);
            }
        }
        // Longer than the half second that a gap may take to close.
        let quiet = Duration::from_millis(if round < 60 { 20 } else { 2000 });
        let Ok(batch) = tokio::time::timeout(quiet, receiver.next()).await else {
            if round < 60 {
                continue;
            }
            break;
        };
        for (chat, id) in ids(&batch.unwrap()) {
            let last = seen.get_mut(&chat).unwrap();
            assert_eq!(id, *last + 1, "seed {seed}: chat {chat}");
            *last = id;
        }
        let state = receiver.boxes.session_state();
        for saved in &state.channels {
            assert!(saved.pts <= seen[&saved.id], "seed {seed}: {saved:?}");
        }
        assert!(state.pts <= seen[&ACCOUNT], "seed {seed}: account");
    }
    assert_eq!(seen, world.lock().unwrap().pts, "seed {seed}: all came");
    assert!(receiver.held.is_empty(), "seed {seed}");
    let asked: BTreeSet<_> = world.lock().unwrap().asked.iter().map(|a| a.0).collect();
    assert_eq!(asked.len(), chats.len());
}

#[tokio::test]
async fn no_message_is_lost_or_repeated_whatever_the_order() {
    futures_util::future::join_all((0..300).map(play)).await;
}
