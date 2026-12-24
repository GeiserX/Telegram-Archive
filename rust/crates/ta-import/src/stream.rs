//! Serde seeds share a single forward-only decoder. Only individual messages
//! become JSON values. Unrelated sections (including left_chats) are drained.
use std::fmt;
use std::io::{BufReader, BufWriter, Read, Seek, Write};

use serde::Deserialize;
use serde::de::{
    DeserializeSeed, Deserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde_json::{Map, Value, value::RawValue};

use crate::{Error, Result, integer};

// Desktop can emit a filename with an unpaired UTF-16 surrogate. Read
// just that optional field as raw JSON so a bad display name falls back to
// the path basename without weakening validation for message text or paths.
#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    file_name: Option<Box<RawValue>>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

impl Record {
    fn into_value(mut self) -> Value {
        if let Some(raw) = self.file_name
            && let Ok(name) = serde_json::from_str(raw.get())
        {
            self.fields.insert("file_name".into(), name);
        }
        Value::Object(self.fields)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatMeta {
    pub id: Option<i64>,
    pub kind: Option<String>,
    pub name: Option<String>,
    /// The export has no `name`, so ours never replaces an archived one.
    pub placeholder: bool,
}

/// The name of a chat whose object has no `name` key. Desktop leaves it out
/// for Saved Messages, for example. 9.x reads "Unknown" for every such chat.
fn unnamed(kind: Option<&str>) -> String {
    match kind {
        Some("saved_messages") => "Saved Messages",
        _ => crate::importer::UNKNOWN,
    }
    .into()
}

#[derive(Debug)]
pub enum Event {
    Owner(i64),
    /// The chats come without the owner of the export before them.
    NoOwner,
    Begin(ChatMeta),
    Message(Value),
    End(ChatMeta),
}

/// Walk either Desktop JSON shape. An error from the callback immediately
/// stops parsing and is returned unchanged. End is emitted only after the
/// enclosing chat object closes and identity has been checked.
pub fn stream_export(reader: impl Read, mut visit: impl FnMut(Event) -> Result<()>) -> Result<()> {
    let mut decoder = serde_json::Deserializer::from_reader(BufReader::new(reader));
    let mut sink = Sink {
        visit: &mut visit,
        error: None,
        seen: false,
    };
    let result = Node(&mut sink, Kind::Root).deserialize(&mut decoder);
    if let Some(err) = sink.error {
        return Err(err);
    }
    result?;
    decoder.end()?;
    if !sink.seen {
        return Err(Error::NoChats);
    }
    Ok(())
}

struct Sink<'a> {
    visit: &'a mut dyn FnMut(Event) -> Result<()>,
    error: Option<Error>,
    seen: bool,
}

impl Sink<'_> {
    fn fail<E: serde::de::Error>(&mut self, err: Error) -> E {
        self.error = Some(err);
        E::custom("import interrupted")
    }

    fn send<E: serde::de::Error>(&mut self, event: Event) -> std::result::Result<(), E> {
        (self.visit)(event).map_err(|err| self.fail(err))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Root,
    Chats,
    List,
    Chat,
    Messages,
}

struct Node<'s, 'a>(&'s mut Sink<'a>, Kind);

impl<'de> DeserializeSeed<'de> for Node<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<(), D::Error> {
        match self.1 {
            Kind::List | Kind::Messages => d.deserialize_seq(self),
            _ => d.deserialize_map(self),
        }
    }
}

impl<'de> Visitor<'de> for Node<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Telegram Desktop export")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        let Node(sink, kind) = self;
        if kind == Kind::List {
            while seq.next_element_seed(Node(sink, Kind::Chat))?.is_some() {}
        } else {
            while let Some(message) = seq.next_element::<Record>()? {
                sink.send(Event::Message(message.into_value()))?;
            }
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let Node(sink, kind) = self;
        let mut meta = ChatMeta::default();
        let mut named = false;
        let mut started = false;
        let mut full = false;
        let mut owner_seen = false;
        let mut deferred = None;
        while let Some(key) = map.next_key::<String>()? {
            if kind == Kind::Chats {
                if key == "list" {
                    map.next_value_seed(Node(sink, Kind::List))?;
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
                continue;
            }
            match key.as_str() {
                "personal_information" if kind == Kind::Root && !started && !full => {
                    owner_seen = true;
                    let info = map.next_value::<Value>()?;
                    if let Some(owner) = integer(&info["user_id"]).filter(|id| *id > 0) {
                        sink.send(Event::Owner(owner))?;
                    }
                }
                "chats" if kind == Kind::Root && !started && !full => {
                    full = true;
                    if !owner_seen {
                        sink.send(Event::NoOwner)?;
                    }
                    map.next_value_seed(Node(sink, Kind::Chats))?;
                }
                "id" | "type" if started => return Err(sink.fail(Error::LateIdentity)),
                "id" => meta.id = integer(&map.next_value::<Value>()?),
                "type" => meta.kind = map.next_value::<Option<String>>()?,
                "name" => {
                    named = true;
                    meta.name = map.next_value::<Option<String>>()?;
                }
                "messages" if full || started => {
                    return Err(A::Error::custom("duplicate chat data"));
                }
                "messages" => {
                    sink.seen = true;
                    started = true;
                    if meta.id.is_some() && meta.kind.is_some() {
                        sink.send(Event::Begin(meta.clone()))?;
                        map.next_value_seed(Node(sink, Kind::Messages))?;
                    } else {
                        // A missing type can mean private chat, or a type
                        // yet to arrive. Defer only this nonstandard shape
                        // to an anonymous file so no wrong-id writes escape.
                        let file = tempfile::tempfile().map_err(|e| sink.fail(e.into()))?;
                        let mut out = BufWriter::new(file);
                        let mut save = |event| {
                            if let Event::Message(msg) = event {
                                serde_json::to_writer(&mut out, &msg)?;
                                out.write_all(b"\n")?;
                            }
                            Ok(())
                        };
                        let mut spool = Sink {
                            visit: &mut save,
                            error: None,
                            seen: false,
                        };
                        let result = map.next_value_seed(Node(&mut spool, Kind::Messages));
                        if let Some(err) = spool.error {
                            return Err(sink.fail(err));
                        }
                        result?;
                        out.rewind().map_err(|e| sink.fail(e.into()))?;
                        deferred = Some(
                            out.into_inner()
                                .map_err(|e| sink.fail(e.into_error().into()))?,
                        );
                    }
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        // The name can follow the messages, so only the end of the object shows
        // that it is missing. An explicit null stays without a name.
        if started && !named {
            meta.name = Some(unnamed(meta.kind.as_deref()));
            meta.placeholder = true;
        }
        if let Some(file) = deferred {
            sink.send(Event::Begin(meta.clone()))?;
            for msg in serde_json::Deserializer::from_reader(BufReader::new(file)).into_iter() {
                let value = msg.map_err(|e| sink.fail(e.into()))?;
                sink.send(Event::Message(value))?;
            }
        }
        if started {
            sink.send(Event::End(meta))?;
        }
        Ok(())
    }
}
