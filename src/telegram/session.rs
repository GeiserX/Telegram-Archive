//! A JSON-backed grammers session.
//!
//! `grammers-session`'s SQLite storage links a second bundled SQLite copy
//! (`libsql`/`libsql_ffi`), which collides with `sqlx`'s `libsqlite3-sys` at
//! link time. This storage keeps the same `SessionData` in memory and writes it
//! to `<path>` as JSON after every mutation.
//!
//! The file at `<path>` is never a Telethon session: when a Python Telethon
//! `.session` exists, [`crate::telegram::telethon`] imports its authorization
//! keys into a separate `<name>.json` first and leaves the SQLite file alone.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use grammers_session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_session::{BoxFuture, Session, SessionData};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct StoredSession {
    home_dc: i32,
    dc_options: HashMap<i32, DcOption>,
    peer_infos: HashMap<PeerId, PeerInfo>,
    updates_state: UpdatesState,
}

impl From<&SessionData> for StoredSession {
    fn from(data: &SessionData) -> Self {
        Self {
            home_dc: data.home_dc,
            dc_options: data.dc_options.clone(),
            peer_infos: data.peer_infos.clone(),
            updates_state: data.updates_state.clone(),
        }
    }
}

impl From<StoredSession> for SessionData {
    fn from(stored: StoredSession) -> Self {
        Self {
            home_dc: stored.home_dc,
            dc_options: stored.dc_options,
            peer_infos: stored.peer_infos,
            updates_state: stored.updates_state,
        }
    }
}

/// Parse the on-disk form used by [`JsonSession`].
///
/// Returns `None` for bytes that are not a grammers JSON session (for example
/// a Telethon SQLite database). Callers use this to recognise a legacy Rust
/// session without treating every unreadable file as one.
pub(crate) fn decode_session(bytes: &[u8]) -> Option<SessionData> {
    serde_json::from_slice::<StoredSession>(bytes)
        .ok()
        .map(SessionData::from)
}

/// Write `data` to `path` in the [`JsonSession`] format, atomically.
///
/// This is the single serializer shared by [`JsonSession`] and the Telethon
/// importer, so both always produce the same layout.
pub(crate) fn write_session_data(path: &Path, data: &SessionData) -> io::Result<()> {
    let stored = StoredSession::from(data);
    let bytes = serde_json::to_vec(&stored).map_err(io::Error::other)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

pub struct JsonSession {
    data: Mutex<SessionData>,
    path: PathBuf,
}

impl JsonSession {
    pub fn open(path: &Path) -> io::Result<Self> {
        let data = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<StoredSession>(&bytes) {
                Ok(stored) => SessionData::from(stored),
                Err(error) => {
                    // Never rename or delete the file: it may be a Telethon
                    // SQLite session that the importer has not handled, and
                    // destroying it would force a fresh login.
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "existing session file {} is not a grammers JSON session ({error}); \
                             refusing to overwrite it",
                            path.display()
                        ),
                    ));
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => SessionData::default(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            data: Mutex::new(data),
            path: path.to_path_buf(),
        })
    }

    fn save(&self, data: &SessionData) -> io::Result<()> {
        write_session_data(&self.path, data)
    }

    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, SessionData>> {
        self.data
            .lock()
            .map_err(|_| io::Error::other("session lock poisoned"))
    }
}

impl Session for JsonSession {
    type Error = io::Error;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self.lock()?.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut data = self.lock()?;
            data.home_dc = dc_id;
            self.save(&data)
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        Ok(self.lock()?.dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let option = dc_option.clone();
        Box::pin(async move {
            let mut data = self.lock()?;
            data.dc_options.insert(option.id, option);
            self.save(&data)
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move { Ok(self.lock()?.peer_infos.get(&peer).cloned()) })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut data = self.lock()?;
            data.peer_infos
                .entry(peer.id())
                .or_insert_with(|| peer.clone())
                .extend_info(&peer);
            self.save(&data)
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move { Ok(self.lock()?.updates_state.clone()) })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let mut data = self.lock()?;
            match update {
                UpdateState::All(state) => data.updates_state = state,
                UpdateState::Primary { pts, date, seq } => {
                    data.updates_state.pts = pts;
                    data.updates_state.date = date;
                    data.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => data.updates_state.qts = qts,
                UpdateState::Channel { id, pts } => {
                    data.updates_state
                        .channels
                        .retain(|channel| channel.id != id);
                    data.updates_state.channels.push(ChannelState { id, pts });
                }
            }
            self.save(&data)
        })
    }
}
