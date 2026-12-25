use super::*;
use crate::{
    Backup, Retry,
    tl::{
        Identifiable, Serializable,
        enums::{Message, Peer},
    },
    updates::Inbox,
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
    /// When each request came.
    times: Vec<Instant>,
    /// Never answer.
    hang: bool,
    timeout: Option<i32>,
    /// Name a changed channel without its newest post.
    only_notices: bool,
    /// Answer the next channel request with "too long".
    long: bool,
    fail: BTreeMap<i64, (i32, &'static str)>,
    /// Fail every request of this chat.
    down: BTreeMap<i64, (i32, &'static str)>,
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

    fn failed(&mut self, chat: i64) -> Result<(), Failed> {
        let failed = self.down.get(&chat).copied();
        if let Some((code, name)) = failed.or_else(|| self.fail.remove(&chat)) {
            return Err(Failed(code, name));
        }
        if let Some(random) = &mut self.random
            && random.below(6) == 0
        {
            return Err(match random.below(3) {
                0 => Failed(500, "INTERNAL"),
                1 => Failed(400, "PERSISTENT_TIMESTAMP_INVALID"),
                _ => Failed(420, "FLOOD_WAIT_4"),
            });
        }
        Ok(())
    }

    fn difference(&mut self, from: i32) -> Result<Difference, Failed> {
        self.asked.push((ACCOUNT, from));
        self.times.push(Instant::now());
        self.failed(ACCOUNT)?;
        let pts = self.pts[&ACCOUNT];
        // Real Telegram names a changed channel, and can add its newest post.
        let mut other_updates = Vec::new();
        for (&chat, &pts) in self.pts.iter().filter(|(chat, _)| **chat != ACCOUNT) {
            other_updates.push(too_long(chat, Some(pts)));
            if !self.only_notices {
                other_updates.push(new(chat, pts));
            }
        }
        Ok(types::updates::Difference {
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
        .into())
    }

    fn channel_difference(&mut self, chat: i64, from: i32) -> Result<ChannelDifference, Failed> {
        self.asked.push((chat, from));
        self.times.push(Instant::now());
        self.failed(chat)?;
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
            world
                .difference(request.pts)
                .map(|answer| answer.to_bytes())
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
        }
        .map_err(|Failed(error_code, name)| {
            let error_message = name.into();
            InvocationError::Rpc(
                types::RpcError {
                    error_code,
                    error_message,
                }
                .into(),
            )
        });
        world.stir();
        let (random, hang) = (world.random.is_some(), world.hang);
        Box::pin(async move {
            if hang {
                std::future::pending::<()>().await;
            }
            // Only here can a test drop a request on its way by chance.
            if random {
                tokio::task::yield_now().await;
            }
            answer
        })
    }
}

type Setup = (
    Arc<ErasedSession>,
    mpsc::Receiver<UpdatesLike>,
    Arc<Mutex<World>>,
);

/// The positions that we stored, and the server's newest ones, by chat.
async fn setup(chats: &[(i64, i32, i32)]) -> Setup {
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
    (session, rx, Arc::new(Mutex::new(world)))
}

const CATCH_UP: UpdatesConfiguration = UpdatesConfiguration { catch_up: true };

async fn start(chats: &[(i64, i32, i32)]) -> (UpdatesReceiver, Arc<Mutex<World>>) {
    let (session, rx, world) = setup(chats).await;
    let receiver = UpdatesReceiver::create(Server(world.clone()), session, rx, CATCH_UP).await;
    (receiver.unwrap(), world)
}

/// Longer than a loaded machine needs for an answer, and than the half second
/// that a gap may take to close.
const QUIET: u64 = 1500;
/// The same after a server error.
const PAUSED: u64 = 4000;

/// No request within two seconds of the one before, on any machine.
fn assert_paced(times: &[Instant]) {
    let gaps: Vec<_> = times.windows(2).map(|t| t[1] - t[0]).collect();
    assert!(gaps.iter().all(|gap| *gap >= PACE), "{gaps:?}");
}

/// Every message until nothing comes for this long.
async fn drain(receiver: &mut UpdatesReceiver, quiet: u64) -> Vec<(i64, i32)> {
    let mut all = Vec::new();
    let mut batches = 0;
    while let Ok(batch) = tokio::time::timeout(Duration::from_millis(quiet), receiver.next()).await
    {
        batches += 1;
        assert!(batches < 100, "batches keep coming");
        all.extend(ids(&batch.unwrap()));
    }
    all
}

#[tokio::test]
async fn too_long_starts_at_the_stored_position() {
    let (mut receiver, world) = start(&[(1, 10, 10), (2, 10, 10)]).await;
    drain(&mut receiver, QUIET).await;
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
                drain(&mut receiver, QUIET).await,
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
    assert_eq!(drain(&mut receiver, QUIET).await, [(3, 69), (3, 70)]);
    assert_eq!(asked(), [(3, 68)]);
}

/// The account's answer names a new channel, with its newest position and
/// maybe its newest post, before the listener reads the messages that came
/// during its start.
#[tokio::test]
async fn a_message_of_a_new_channel_during_the_start_comes_once() {
    for (with_hash, only_notices, pushed) in [
        (true, true, 2),
        (false, true, 2),
        (true, false, 2),
        (false, false, 2),
        // The push of the newest post got lost.
        (true, false, 1),
        (false, false, 1),
    ] {
        let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 10)]).await;
        if with_hash {
            let peer = PeerInfo::Channel {
                id: 3,
                auth: Some(PeerAuth::from_hash(300)),
                kind: None,
            };
            receiver.session.cache_peer(peer).await.unwrap();
        }
        {
            let mut world = world.lock().unwrap();
            world.only_notices = only_notices;
            world.pts.insert(3, 70);
            let posts = [world.post(3), world.post(3)];
            for post in posts.into_iter().take(pushed) {
                world.send(vec![post]);
            }
        }
        let case = (with_hash, only_notices, pushed);
        let all = drain(&mut receiver, QUIET).await;
        assert_eq!(all, [(3, 71), (3, 72)], "{case:?}");
        assert_eq!(position(&receiver, 3), Some(72));
        // The new channel needs no request, with or without its hash.
        assert_eq!(world.lock().unwrap().asked, [(ACCOUNT, 5), (1, 10)]);
    }
}

/// The newest post of a new channel waits for the updates before it. A stop in
/// that time must bring it again.
#[tokio::test]
async fn a_waiting_message_of_a_new_channel_holds_the_account_position() {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 6)]).await;
    world.lock().unwrap().pts.insert(3, 70);
    let mut all = Vec::new();
    for (posts, account) in [(vec![(ACCOUNT, 6)], 5), (vec![(3, 70)], 6)] {
        assert_eq!(ids(&receiver.next().await.unwrap()), posts);
        receiver.sync_update_state().await.unwrap();
        let state = receiver.session.updates_state().await.unwrap();
        assert_eq!(state.pts, account);
        all.extend(state.channels);
    }
    assert_eq!(all, [ChannelState { id: 3, pts: 70 }]);
}

/// Other chats never stop, so the queue is never quiet. The new channel's post
/// still comes, and only after it the account position is saved.
#[tokio::test]
async fn a_busy_account_does_not_hold_back_a_new_channel() {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 6), (1, 10, 10)]).await;
    world.lock().unwrap().pts.insert(3, 70);
    let busy = tokio::spawn(async move {
        loop {
            {
                let mut world = world.lock().unwrap();
                let post = world.post(1);
                world.send(vec![post]);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let begin = Instant::now();
    let mut all = Vec::new();
    while !all.contains(&(3, 70)) {
        assert!(
            begin.elapsed() < Duration::from_secs(5),
            "still held after {all:?}"
        );
        all.extend(ids(&receiver.next().await.unwrap()));
        receiver.sync_update_state().await.unwrap();
        let state = receiver.session.updates_state().await.unwrap();
        let came = all.contains(&(3, 70));
        assert_eq!(state.pts, if came { 6 } else { 5 });
        assert_eq!(state.channels.iter().any(|c| c.id == 3), came);
    }
    busy.abort();
    all.retain(|(chat, _)| *chat == 1);
    assert!(all.iter().map(|m| m.1).eq(11..11 + all.len() as i32));
}

/// The count was one too high. One silence then lets all new channels go.
#[tokio::test]
async fn new_channels_share_one_wait() {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 6)]).await;
    let posts: Vec<_> = (11..=30).map(|chat| (chat, 70)).collect();
    world.lock().unwrap().pts.extend(posts.iter().copied());
    assert_eq!(ids(&receiver.next().await.unwrap()), [(ACCOUNT, 6)]);
    receiver.fresh.iter_mut().for_each(|f| f.0 += 1);
    let begin = Instant::now();
    let mut all = Vec::new();
    while all.len() < posts.len() {
        all.extend(ids(&receiver.next().await.unwrap()));
    }
    assert_eq!(all, posts);
    assert!(begin.elapsed() >= SETTLE && begin.elapsed() < SETTLE * 10);
}

/// While a post of a new channel is held, the next one arrives. The channel
/// must not begin at that one.
#[tokio::test]
async fn a_held_message_of_a_new_channel_goes_before_the_next_one() {
    for only_notice in [false, true] {
        let (mut receiver, world) = start(&[(ACCOUNT, 5, 6)]).await;
        let peer = PeerInfo::Channel {
            id: 3,
            auth: Some(PeerAuth::from_hash(300)),
            kind: None,
        };
        receiver.session.cache_peer(peer).await.unwrap();
        world.lock().unwrap().pts.insert(3, 70);
        assert_eq!(ids(&receiver.next().await.unwrap()), [(ACCOUNT, 6)]);
        {
            let mut world = world.lock().unwrap();
            let post = world.post(3);
            world.send(vec![if only_notice {
                too_long(3, Some(71))
            } else {
                post
            }]);
        }
        let all = drain(&mut receiver, QUIET).await;
        assert_eq!(all, [(3, 70), (3, 71)], "{only_notice}");
    }
}

#[tokio::test]
async fn a_reconnect_brings_each_missed_channel_message_once() {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 10), (2, 20, 20)]).await;
    drain(&mut receiver, QUIET).await;
    {
        let mut world = world.lock().unwrap();
        world.asked.clear();
        for chat in [ACCOUNT, 1, 1, 2] {
            world.post(chat);
        }
        let push = world.push.as_ref().unwrap();
        push.try_send(UpdatesLike::ConnectionClosed).unwrap();
    }
    let got = drain(&mut receiver, QUIET).await;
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

/// The second gap opens before the first one is due.
#[tokio::test]
async fn two_gaps_close_after_half_a_second_each() {
    for pair in [[1, 2], [1, ACCOUNT], [ACCOUNT, 1]] {
        let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 10), (2, 10, 10)]).await;
        drain(&mut receiver, QUIET).await;
        let mut got = Vec::new();
        for chat in pair {
            {
                let mut world = world.lock().unwrap();
                world.post(chat);
                let post = world.post(chat);
                world.send(vec![post]);
            }
            got.extend(drain(&mut receiver, 200).await);
        }
        got.extend(drain(&mut receiver, QUIET).await);
        let first = |chat| if chat == ACCOUNT { 6 } else { 11 };
        let all = pair.map(|chat| [(chat, first(chat)), (chat, first(chat) + 1)]);
        assert_eq!(got, all.concat());
    }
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
        assert_eq!(drain(&mut receiver, PAUSED).await, [(1, 11), (1, 12)]);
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
    assert_eq!(drain(&mut receiver, QUIET).await, [(1, 12)]);
}

fn position(receiver: &UpdatesReceiver, id: i64) -> Option<i32> {
    receiver.known().iter().find(|c| c.id == id).map(|c| c.pts)
}

async fn an_error_ends_only_its_channel(code: i32, name: &'static str, kept: Option<i32>) {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 11), (2, 10, 11)]).await;
    {
        let mut world = world.lock().unwrap();
        world.fail.insert(1, (code, name));
        let post = world.post(ACCOUNT);
        world.send(vec![post]);
    }
    let got = drain(&mut receiver, PAUSED).await;
    assert_eq!(got, [(ACCOUNT, 6), (2, 11)], "{name}");
    let asked = world.lock().unwrap().asked.clone();
    assert_eq!(asked, [(ACCOUNT, 5), (1, 10), (2, 10)], "{name}");
    assert_eq!(position(&receiver, 1), kept, "{name}");
}

#[tokio::test]
async fn a_channel_that_we_cannot_read_is_forgotten() {
    an_error_ends_only_its_channel(400, "CHANNEL_INVALID", None).await;
    an_error_ends_only_its_channel(406, "CHANNEL_PRIVATE", None).await;
}

#[tokio::test]
async fn a_bad_position_ends_only_its_channel() {
    an_error_ends_only_its_channel(400, "PERSISTENT_TIMESTAMP_INVALID", Some(10)).await;
    an_error_ends_only_its_channel(500, "PERSISTENT_TIMESTAMP_OUTDATED", Some(10)).await;
}

#[tokio::test]
async fn a_server_error_ends_only_its_channel() {
    for (code, name) in [(502, "BAD_GATEWAY"), (503, "Timeout"), (-503, "Timeout")] {
        an_error_ends_only_its_channel(code, name, Some(10)).await;
    }
}

#[tokio::test]
async fn an_unknown_error_ends_only_its_channel() {
    let log = ta_say::capture();
    an_error_ends_only_its_channel(400, "SOMETHING_NEW", Some(10)).await;
    let line = "WARNING - telegram_archive.listener - Could not get the missed updates of a channel: Telegram RPC 400; asking again after its next update, or in 15 minutes";
    assert_eq!(log.take(), [line]);
}

#[tokio::test]
async fn an_error_about_the_login_ends_the_listener() {
    for (code, name) in [
        (401, "SESSION_REVOKED"),
        (406, "AUTH_KEY_DUPLICATED"),
        (400, "AUTH_KEY_UNREGISTERED"),
    ] {
        for chat in [ACCOUNT, 1] {
            let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 11)]).await;
            world.lock().unwrap().down.insert(chat, (code, name));
            let error = loop {
                if let Err(error) = receiver.next().await {
                    break error;
                }
            };
            assert!(error.is(name));
        }
    }
}

/// Channel 1 gets a post every 100 ms and never an answer. Channel 2 and the
/// private chat still get theirs, and once channel 1 answers, so does it.
async fn a_failing_channel(code: i32, name: &'static str) -> usize {
    let (mut receiver, world) = start(&[(ACCOUNT, 5, 5), (1, 10, 11), (2, 10, 10)]).await;
    drain(&mut receiver, QUIET).await;
    {
        let mut world = world.lock().unwrap();
        world.asked.clear();
        world.times.clear();
        world.down.insert(1, (code, name));
        // This one does not arrive, so every later one shows a gap.
        world.post(1);
    }
    let mut got = Vec::new();
    let mut sent = Vec::new();
    for _ in 0..30 {
        {
            let mut world = world.lock().unwrap();
            for chat in [1, 2, ACCOUNT] {
                let post = world.post(chat);
                world.send(vec![post]);
                if chat != 1 {
                    sent.push((chat, world.pts[&chat]));
                }
            }
        }
        got.extend(drain(&mut receiver, 100).await);
    }
    got.extend(drain(&mut receiver, QUIET).await);
    assert_eq!(got, sent, "{name}");
    let asked = {
        let mut world = world.lock().unwrap();
        world.down.clear();
        let post = world.post(1);
        world.send(vec![post]);
        assert_paced(&world.times);
        assert!(world.asked.iter().all(|a| a.0 == 1), "{:?}", world.asked);
        world.asked.len()
    };
    if code != 420 {
        let all: Vec<_> = (12..=43).map(|id| (1, id)).collect();
        assert_eq!(drain(&mut receiver, PAUSED).await, all);
    }
    assert_eq!(
        position(&receiver, 1),
        Some(if code == 420 { 11 } else { 43 })
    );
    asked
}

#[tokio::test]
async fn a_failing_channel_holds_back_no_other_chat_and_is_not_asked_in_a_loop() {
    assert!(a_failing_channel(503, "Timeout").await >= 2);
    // Telegram told us to wait, so there is no second one.
    assert_eq!(a_failing_channel(420, "FLOOD_WAIT_300").await, 1);
}

#[tokio::test]
async fn a_flood_wait_stops_the_requests_of_all_channels() {
    let (mut receiver, world) = start(&[(1, 10, 11), (2, 10, 11), (3, 10, 11)]).await;
    world
        .lock()
        .unwrap()
        .fail
        .insert(1, (420, "FLOOD_WAIT_300"));
    assert_eq!(drain(&mut receiver, QUIET).await, []);
    assert_eq!(world.lock().unwrap().asked, [(1, 10)]);
    // After the wait, the next post of a channel brings all it missed.
    receiver.channel_flood = Flood(Some(Instant::now()));
    {
        let mut world = world.lock().unwrap();
        let post = world.post(2);
        world.send(vec![post]);
    }
    assert_eq!(drain(&mut receiver, QUIET).await, [(2, 11), (2, 12)]);
}

#[tokio::test]
async fn an_error_of_the_account_holds_back_no_channel() {
    for (code, name) in [(420, "FLOOD_WAIT_300"), (400, "SOMETHING_NEW")] {
        let (mut receiver, world) = start(&[(ACCOUNT, 5, 6), (1, 10, 11)]).await;
        world.lock().unwrap().down.insert(ACCOUNT, (code, name));
        assert_eq!(drain(&mut receiver, QUIET).await, [(1, 11)], "{name}");
        let state = receiver.boxes.session_state();
        assert_eq!((state.pts, state.date, state.seq), (5, 1, 0), "{name}");
        // The next private message brings the missed one too.
        receiver.account_flood = Flood::default();
        {
            let mut world = world.lock().unwrap();
            world.down.clear();
            let post = world.post(ACCOUNT);
            world.send(vec![post]);
        }
        let got = drain(&mut receiver, QUIET).await;
        assert_eq!(got, [(ACCOUNT, 6), (ACCOUNT, 7)], "{name}");
    }
}

/// The listener keeps its own count of failures, here with one retry. It also
/// drops the wait for a batch all the time.
#[tokio::test(start_paused = true)]
async fn server_errors_of_the_account_do_not_end_the_listener() {
    let (session, rx, world) = setup(&[(ACCOUNT, 5, 6), (1, 10, 11)]).await;
    let down = (-500, "No workers running");
    world.lock().unwrap().down.insert(ACCOUNT, down);
    let server = Server(world.clone());
    let backup = Backup {
        wire: &server,
        session: &*session,
        retry: Retry::quick(1, Duration::from_millis(1)),
        account: None,
    };
    let mut listener = Inbox::attach(&mut Some(Inbox::new(rx)), backup, |rx| {
        UpdatesReceiver::create(server.clone(), session.clone(), rx, CATCH_UP)
    })
    .await
    .unwrap();
    let started = Instant::now();
    let got = loop {
        let wait = Duration::from_millis(300);
        if let Ok(batch) = tokio::time::timeout(wait, listener.batch()).await {
            break ids(batch.unwrap());
        }
        assert!(started.elapsed().as_secs() < 60, "no batch");
    };
    assert_eq!(got, [(1, 11)]);
    let asked = world.lock().unwrap().asked.clone();
    assert_paced(&world.lock().unwrap().times[..asked.len() - 1]);
    let (last, account) = asked.split_last().unwrap();
    assert_eq!(*last, (1, 10));
    assert!(account.iter().all(|a| *a == (ACCOUNT, 5)));
    assert_eq!(account.len(), TRIES as usize + 1);
}

/// The notice about an unknown channel comes with its access hash while other
/// channels wait. The listener must get that hash before the request.
#[tokio::test(start_paused = true)]
async fn a_new_channel_during_the_first_checks_keeps_its_hash() {
    let (session, rx, world) = setup(&[(1, 10, 10), (2, 10, 10)]).await;
    let server = Server(world.clone());
    let backup = Backup {
        wire: &server,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let mut listener = Inbox::attach(&mut Some(Inbox::new(rx)), backup, |rx| {
        UpdatesReceiver::create(server.clone(), session.clone(), rx, CATCH_UP)
    })
    .await
    .unwrap();
    {
        let mut world = world.lock().unwrap();
        world.pts.insert(3, 70);
        let chat = types::ChannelForbidden {
            broadcast: true,
            megagroup: false,
            monoforum: false,
            id: 3,
            access_hash: 300,
            title: "Demo".into(),
            until_date: None,
        };
        let notice = envelope(vec![too_long(3, Some(68))], vec![], vec![chat.into()]);
        world.push.as_ref().unwrap().try_send(notice).unwrap();
    }
    // The tasks between the socket and the receiver pass it on.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut got = Vec::new();
    let wait = Duration::from_millis(QUIET);
    while let Ok(batch) = tokio::time::timeout(wait, listener.batch()).await {
        got.extend(ids(batch.unwrap()));
        listener.ack().await.unwrap();
    }
    assert_eq!(got, [(3, 69), (3, 70)]);
    assert_eq!(world.lock().unwrap().asked, [(1, 10), (2, 10), (3, 68)]);
}

/// The earlier post of a new channel is the last of many updates that waited
/// before the receiver's own queue. Its newest one waits for all of them.
#[tokio::test(start_paused = true)]
async fn a_new_channel_waits_for_the_whole_queue_of_the_start() {
    let (session, rx, world) = setup(&[(ACCOUNT, 5, 6), (1, 10, 10)]).await;
    let server = Server(world.clone());
    let backup = Backup {
        wire: &server,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    {
        let mut world = world.lock().unwrap();
        world.pts.insert(3, 70);
        let mut posts: Vec<_> = (0..300).map(|_| world.post(1)).collect();
        posts.push(world.post(3));
        world.post(3);
        for post in posts {
            world.send(vec![post]);
        }
    }
    let mut listener = Inbox::attach(&mut Some(Inbox::new(rx)), backup, |rx| {
        UpdatesReceiver::create(server.clone(), session.clone(), rx, CATCH_UP)
    })
    .await
    .unwrap();
    let mut got = Vec::new();
    let wait = Duration::from_millis(QUIET);
    while let Ok(batch) = tokio::time::timeout(wait, listener.batch()).await {
        got.extend(ids(batch.unwrap()));
        listener.ack().await.unwrap();
    }
    got.retain(|(chat, _)| *chat == 3);
    assert_eq!(got, [(3, 71), (3, 72)]);
}

#[tokio::test(start_paused = true)]
async fn many_failing_channels_are_asked_slowly_with_one_warning() {
    let mut chats: Vec<_> = (1..=20).map(|id| (id, 10, 11)).collect();
    chats.push((ACCOUNT, 5, 5));
    let (mut receiver, world) = start(&chats).await;
    let down = (1..=20).map(|id| (id, (503, "Timeout")));
    world.lock().unwrap().down.extend(down);
    let log = ta_say::capture();
    assert_eq!(ids(&receiver.next().await.unwrap()), []);
    world.lock().unwrap().times.clear();
    // The clock stands still while anything can run, so these are 7 seconds.
    for _ in 0..70 {
        let (sent, id) = {
            let mut world = world.lock().unwrap();
            let post = world.post(ACCOUNT);
            world.send(vec![post]);
            (Instant::now(), world.pts[&ACCOUNT])
        };
        assert_eq!(ids(&receiver.next().await.unwrap()), [(ACCOUNT, id)]);
        assert_eq!(sent.elapsed(), Duration::ZERO, "the message waited");
        // Go on with the channels until the next message.
        let more = tokio::time::timeout(Duration::from_millis(100), receiver.next()).await;
        assert!(more.is_err(), "{more:?}");
    }
    let asked = {
        let world = world.lock().unwrap();
        assert_paced(&world.times);
        world.times.len()
    };
    assert_eq!(asked, 4);
    let line = "WARNING - telegram_archive.listener - Could not get the missed updates of at least one channel: Telegram RPC 503; asking again after its next update, or in 15 minutes";
    assert_eq!(log.take(), [line]);
    // The pause ended no channel.
    let all: Vec<_> = (1..=20).collect();
    assert_eq!(receiver.waiting(&all).len(), 20 - asked);
    assert!(all.iter().all(|&id| position(&receiver, id) == Some(10)));
}

/// The listener drops the wait for a batch while a request is on its way. The
/// next request keeps its distance.
#[tokio::test(start_paused = true)]
async fn a_dropped_request_keeps_the_pause() {
    for chat in [ACCOUNT, 1] {
        let (mut receiver, world) = start(&[(chat, 5, 6), (2, 10, 11)]).await;
        let down = [chat, 2].map(|id| (id, (503, "Timeout")));
        world.lock().unwrap().down.extend(down);
        for round in 0..70 {
            let wait = Duration::from_millis(100);
            let more = tokio::time::timeout(wait, receiver.next()).await;
            assert!(more.is_err(), "{more:?}");
            // The first request got its error, and no later one gets any.
            world.lock().unwrap().hang = true;
            assert!(round > 0 || world.lock().unwrap().asked.len() == 1);
        }
        let world = world.lock().unwrap();
        assert_paced(&world.times);
        assert!(world.times.len() >= 3, "{:?}", world.asked);
    }
}

#[tokio::test(start_paused = true)]
async fn a_closed_connection_ends_the_pause_without_a_request() {
    let (mut receiver, world) = start(&[(1, 10, 11), (2, 10, 11)]).await;
    world.lock().unwrap().down.insert(1, (503, "Timeout"));
    let wait = Duration::from_millis(100);
    let more = tokio::time::timeout(wait, receiver.next()).await;
    assert!(more.is_err(), "{more:?}");
    world.lock().unwrap().push = None;
    let closed = receiver.next().await;
    assert!(
        matches!(closed, Err(InvocationError::Dropped(_))),
        "{closed:?}"
    );
    assert_eq!(world.lock().unwrap().asked, [(1, 10)]);
}

#[tokio::test]
async fn an_update_that_the_difference_covered_makes_no_batch() {
    let (mut receiver, world) = start(&[(1, 10, 10), (2, 10, 10)]).await;
    {
        let mut world = world.lock().unwrap();
        for _ in 0..5 {
            let post = world.post(1);
            world.send(vec![post]);
        }
    }
    let mut batches = Vec::new();
    while let Ok(batch) = tokio::time::timeout(Duration::from_millis(QUIET), receiver.next()).await
    {
        batches.push(ids(&batch.unwrap()).len());
    }
    // The one without updates is the check of channel 2. The five envelopes
    // that waited add none.
    let empty = batches.iter().filter(|&&n| n == 0).count();
    assert_eq!(
        (batches.iter().sum::<usize>(), empty),
        (5, 1),
        "{batches:?}"
    );
    assert_eq!(position(&receiver, 1), Some(15));
}

#[tokio::test]
async fn a_channel_without_its_hash_is_dropped_without_a_request() {
    let (mut receiver, world) = start(&[(1, 10, 10)]).await;
    receiver.boxes = MessageBoxes::load(UpdatesState {
        channels: vec![ChannelState { id: 7, pts: 3 }],
        ..Default::default()
    });
    assert_eq!(drain(&mut receiver, QUIET).await, []);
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
    // One channel has no stored position. It starts anywhere, then misses none.
    let peer = PeerInfo::Channel {
        id: 7,
        auth: Some(PeerAuth::from_hash(700)),
        kind: None,
    };
    receiver.session.cache_peer(peer).await.unwrap();
    world.lock().unwrap().pts.insert(7, 10);
    world.lock().unwrap().random = Some(Random(seed));
    for round in 0.. {
        if round < 60 {
            world.lock().unwrap().stir();
        } else if round == 60 {
            // End with one last message in each chat, without failures.
            receiver.account_flood = Flood::default();
            receiver.channel_flood = Flood::default();
            let mut world = world.lock().unwrap();
            world.random = None;
            for chat in 0..=7 {
                let post = world.post(chat);
                world.send(vec![post]);
            }
        }
        let quiet = Duration::from_millis(if round < 60 { 20 } else { PAUSED });
        let Ok(batch) = tokio::time::timeout(quiet, receiver.next()).await else {
            if round < 60 {
                continue;
            }
            break;
        };
        for (chat, id) in ids(&batch.unwrap()) {
            let last = seen.entry(chat).or_insert(id - 1);
            assert_eq!(id, *last + 1, "seed {seed}: chat {chat}");
            *last = id;
        }
        let state = receiver.boxes.session_state();
        for saved in &state.channels {
            if let Some(last) = seen.get(&saved.id) {
                assert!(saved.pts <= *last, "seed {seed}: {saved:?}");
            }
        }
        assert!(state.pts <= seen[&ACCOUNT], "seed {seed}: account");
    }
    assert_eq!(seen, world.lock().unwrap().pts, "seed {seed}: all came");
    assert!(receiver.held.is_empty() && receiver.fresh.is_empty());
    let asked: BTreeSet<_> = world.lock().unwrap().asked.iter().map(|a| a.0).collect();
    let missed = chats.iter().filter(|(_, saved, newest)| saved < newest);
    assert!(
        missed.map(|c| c.0).all(|id| asked.contains(&id)),
        "seed {seed}"
    );
}

#[tokio::test]
async fn no_message_is_lost_or_repeated_whatever_the_order() {
    futures_util::future::join_all((0..300).map(play)).await;
}
