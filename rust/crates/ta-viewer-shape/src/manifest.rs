// SPDX-License-Identifier: GPL-3.0-or-later
//! Every field v10 changes or checks, per route and per WebSocket frame.
//! This is the Rust copy of `ROUTES` and `FRAMES` in
//! `rust/parity/viewer/v10_shapes.py`, and `docs/rust-rewrite/API-10.md` lists
//! the same rows. A test compares this table with the document.
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A value with no offset is UTC. An offset is converted to UTC.
    UtcTime,
    /// A value with no offset is in the backup's local time zone.
    LocalTime,
    /// `0` or `1` becomes `false` or `true`. A boolean stays as it is.
    Boolean,
    /// A 64-bit Telegram id: a JSON integer becomes its decimal digits as a
    /// string, which a browser cannot round. A string of digits stays.
    IdString,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::UtcTime => "utc-time",
            Self::LocalTime => "local-time",
            Self::Boolean => "boolean",
            Self::IdString => "id-string",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Key(&'static str),
    /// Every element of a list.
    Items,
    /// Every value of an object whose keys are data, such as custom emoji ids.
    Values,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub path: Vec<Step>,
    pub kind: Kind,
}

impl Field {
    /// The name as the document writes it: `chats[].preview.date`, `{}.ready`.
    pub fn label(&self) -> String {
        let mut out = String::new();
        for step in &self.path {
            match step {
                Step::Items => out.push_str("[]"),
                Step::Values => out.push_str("{}"),
                Step::Key(key) => {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(key);
                }
            }
        }
        out
    }
}

pub struct Route {
    pub method: &'static str,
    pub template: &'static str,
    pub fields: Vec<Field>,
}

pub struct Manifest {
    pub routes: Vec<Route>,
    pub frames: Vec<(&'static str, Vec<Field>)>,
}

/// `chats[].preview.date` as Key("chats"), Items, Key("preview"), Key("date").
fn steps(name: &'static str) -> Vec<Step> {
    let mut out = Vec::new();
    for part in name.split('.') {
        assert!(!part.is_empty(), "bad field name {name}");
        let end = part.find(['[', '{']).unwrap_or(part.len());
        let (key, mut markers) = part.split_at(end);
        if !key.is_empty() {
            out.push(Step::Key(key));
        }
        while !markers.is_empty() {
            if let Some(rest) = markers.strip_prefix("[]") {
                out.push(Step::Items);
                markers = rest;
            } else if let Some(rest) = markers.strip_prefix("{}") {
                out.push(Step::Values);
                markers = rest;
            } else {
                panic!("bad field name {name}");
            }
        }
    }
    out
}

fn fields(kind: Kind, names: &[&'static str]) -> Vec<Field> {
    names
        .iter()
        .map(|name| Field {
            path: steps(name),
            kind,
        })
        .collect()
}

fn under(prefix: &'static str, inner: Vec<Field>) -> Vec<Field> {
    let head = steps(prefix);
    inner
        .into_iter()
        .map(|field| Field {
            path: head.iter().copied().chain(field.path).collect(),
            kind: field.kind,
        })
        .collect()
}

fn join<const N: usize>(parts: [Vec<Field>; N]) -> Vec<Field> {
    parts.into_iter().flatten().collect()
}

use Kind::{Boolean, IdString, LocalTime, UtcTime};

fn transcript_view() -> Vec<Field> {
    fields(UtcTime, &["requested_at", "completed_at"])
}

fn transcript_row() -> Vec<Field> {
    join([
        fields(
            UtcTime,
            &[
                "requested_at",
                "completed_at",
                "created_at",
                "job_stored_at",
            ],
        ),
        fields(Boolean, &["diarize"]),
    ])
}

fn media() -> Vec<Field> {
    join([
        fields(Boolean, &["downloaded", "no_download"]),
        under("transcripts[]", transcript_view()),
        under("transcript", transcript_view()),
    ])
}

fn snapshot() -> Vec<Field> {
    join([
        fields(UtcTime, &["observed_at"]),
        fields(Boolean, &["differs_from_first"]),
    ])
}

/// One message as the messages, pinned and by-date routes and the new_message frame give it.
fn message() -> Vec<Field> {
    join([
        fields(
            UtcTime,
            &[
                "date",
                "edit_date",
                "created_at",
                "deleted_at",
                "sender_account_deleted_at",
            ],
        ),
        fields(
            Boolean,
            &[
                "is_outgoing",
                "is_pinned",
                "is_deleted",
                "text_may_be_truncated",
            ],
        ),
        under("media", media()),
        fields(
            UtcTime,
            &[
                "removed_reactions[].removed_at",
                "removed_reactions[].back_at",
            ],
        ),
        fields(UtcTime, &["reaction_history[].observed_at"]),
        under("snapshots.poll", snapshot()),
        under("snapshots.preview", snapshot()),
    ])
}

fn chat_row() -> Vec<Field> {
    join([
        fields(
            UtcTime,
            &[
                "account_deleted_at",
                "created_at",
                "updated_at",
                "last_message_date",
            ],
        ),
        fields(Boolean, &["is_forum", "is_archived"]),
        fields(IdString, &["avatar_photo_id"]),
    ])
}

fn version() -> Vec<Field> {
    join([
        fields(UtcTime, &["date", "captured_at"]),
        fields(Boolean, &["media_only"]),
        fields(Boolean, &["media[].downloaded", "media[].no_download"]),
        fields(
            UtcTime,
            &["media[].first_seen", "media[].date", "media[].captured_at"],
        ),
    ])
}

fn listener() -> Vec<Field> {
    join([
        fields(LocalTime, &["active_since"]),
        fields(UtcTime, &["last_update_at", "last_rate_limit_at"]),
    ])
}

fn build() -> Manifest {
    let route = |method, template, fields| Route {
        method,
        template,
        fields,
    };
    let routes = vec![
        route(
            "GET",
            "/api/auth/check",
            fields(
                Boolean,
                &[
                    "authenticated",
                    "auth_required",
                    "no_download",
                    "proxy_auth",
                    "setup_required",
                    "oidc_enabled",
                ],
            ),
        ),
        route("POST", "/api/login", fields(Boolean, &["success"])),
        route("POST", "/api/logout", fields(Boolean, &["success"])),
        route(
            "POST",
            "/auth/token",
            fields(Boolean, &["success", "no_download"]),
        ),
        route(
            "GET",
            "/api/stats",
            join([
                fields(UtcTime, &["stats_calculated_at", "last_backup_time"]),
                fields(LocalTime, &["listener_active_since"]),
                fields(
                    Boolean,
                    &[
                        "show_stats",
                        "listener_active",
                        "backup_in_progress",
                        "push_enabled",
                        "enable_notifications",
                    ],
                ),
            ]),
        ),
        route(
            "GET",
            "/api/status",
            join([
                fields(UtcTime, &["backup.last_run", "stats_calculated_at"]),
                fields(Boolean, &["backup.in_progress", "listeners[].active"]),
                under("listeners[]", listener()),
            ]),
        ),
        route(
            "GET",
            "/api/chats",
            join([
                under("chats[]", chat_row()),
                fields(UtcTime, &["chats[].preview.date"]),
                fields(Boolean, &["chats[].preview.outgoing", "has_more"]),
            ]),
        ),
        route("GET", "/api/chats/{chat_ref}", chat_row()),
        route(
            "GET",
            "/api/chats/{chat_ref}/messages",
            under("[]", message()),
        ),
        route(
            "GET",
            "/api/chats/{chat_ref}/pinned",
            under("[]", message()),
        ),
        route("GET", "/api/chats/{chat_ref}/messages/by-date", message()),
        route(
            "GET",
            "/api/chats/{chat_ref}/messages/{message_id}/versions",
            under("[]", version()),
        ),
        route(
            "GET",
            "/api/chats/{chat_ref}/topics",
            join([
                fields(UtcTime, &["topics[].date", "topics[].last_message_date"]),
                fields(
                    Boolean,
                    &[
                        "topics[].is_closed",
                        "topics[].is_pinned",
                        "topics[].is_hidden",
                    ],
                ),
            ]),
        ),
        route(
            "GET",
            "/api/chats/{chat_ref}/stats",
            fields(UtcTime, &["first_message_date", "last_message_date"]),
        ),
        route(
            "GET",
            "/api/chats/{chat_ref}/avatars",
            join([
                fields(UtcTime, &["[].seen_at"]),
                fields(Boolean, &["[].available"]),
            ]),
        ),
        route(
            "GET",
            "/api/chats/{chat_ref}/media",
            join([
                fields(UtcTime, &["items[].message_date", "items[].deleted_at"]),
                fields(Boolean, &["items[].is_deleted", "has_more"]),
                under("items[]", media()),
            ]),
        ),
        route(
            "GET",
            "/api/search/messages",
            join([
                fields(
                    UtcTime,
                    &["results[].date", "results[].chat.account_deleted_at"],
                ),
                fields(
                    Boolean,
                    &[
                        "results[].is_deleted",
                        "results[].chat.is_forum",
                        "has_more",
                        "indexed",
                        "total_capped",
                    ],
                ),
            ]),
        ),
        route(
            "GET",
            "/api/tags/{tag}",
            join([
                fields(UtcTime, &["results[].date"]),
                fields(
                    Boolean,
                    &[
                        "results[].is_outgoing",
                        "has_more",
                        "truncated",
                        "total_capped",
                    ],
                ),
            ]),
        ),
        route(
            "GET",
            "/api/changes",
            fields(UtcTime, &["changes[].date", "next_before"]),
        ),
        route(
            "GET",
            "/api/custom-emoji",
            fields(Boolean, &["{}.text_color", "{}.ready"]),
        ),
        route(
            "GET",
            "/api/transcription/status",
            fields(Boolean, &["enabled", "configured"]),
        ),
        route(
            "GET",
            "/api/media/{media_id}/transcripts",
            under("[]", transcript_row()),
        ),
        route(
            "POST",
            "/api/media/{media_id}/transcripts",
            transcript_row(),
        ),
        route(
            "GET",
            "/api/chats/{chat_ref}/media/{media_key}/transcripts",
            under("[]", transcript_view()),
        ),
        route(
            "POST",
            "/api/chats/{chat_ref}/media/{media_key}/transcripts",
            transcript_view(),
        ),
        route(
            "POST",
            "/media/open/{chat_ref}/{media_key}",
            fields(Boolean, &["ok"]),
        ),
        route(
            "POST",
            "/media/open-path/{chat_ref}/{media_key}",
            fields(Boolean, &["ok"]),
        ),
        route("GET", "/api/push/config", fields(Boolean, &["enabled"])),
        route(
            "GET",
            "/api/notifications/settings",
            fields(Boolean, &["enabled"]),
        ),
        route(
            "GET",
            "/api/admin/viewers",
            join([
                fields(UtcTime, &["viewers[].created_at", "viewers[].updated_at"]),
                fields(Boolean, &["viewers[].is_active", "viewers[].no_download"]),
            ]),
        ),
        route(
            "POST",
            "/api/admin/viewers",
            fields(Boolean, &["is_active", "no_download"]),
        ),
        route(
            "PUT",
            "/api/admin/viewers/{viewer_id}",
            fields(Boolean, &["is_active"]),
        ),
        route(
            "DELETE",
            "/api/admin/viewers/{viewer_id}",
            fields(Boolean, &["success"]),
        ),
        route(
            "GET",
            "/api/admin/chats",
            fields(UtcTime, &["chats[].account_deleted_at"]),
        ),
        route(
            "GET",
            "/api/admin/audit",
            fields(UtcTime, &["logs[].created_at"]),
        ),
        route(
            "GET",
            "/api/admin/tokens",
            join([
                fields(
                    UtcTime,
                    &[
                        "tokens[].expires_at",
                        "tokens[].last_used_at",
                        "tokens[].created_at",
                    ],
                ),
                fields(Boolean, &["tokens[].is_revoked", "tokens[].no_download"]),
            ]),
        ),
        route(
            "POST",
            "/api/admin/tokens",
            join([
                fields(UtcTime, &["expires_at", "created_at"]),
                fields(Boolean, &["no_download"]),
            ]),
        ),
        route(
            "PUT",
            "/api/admin/tokens/{token_id}",
            join([
                fields(UtcTime, &["expires_at"]),
                fields(Boolean, &["is_revoked", "no_download"]),
            ]),
        ),
        route(
            "DELETE",
            "/api/admin/tokens/{token_id}",
            fields(Boolean, &["success"]),
        ),
        route(
            "POST",
            "/api/admin/sessions/end-all",
            fields(Boolean, &["success", "current_session_ended"]),
        ),
    ];
    let frames = vec![
        ("new_message", under("message", message())),
        (
            "edit",
            join([
                fields(UtcTime, &["edit_date"]),
                fields(Boolean, &["edit_hide"]),
                under("media", media()),
            ]),
        ),
        ("delete", fields(UtcTime, &["deleted_at"])),
        ("pin", fields(Boolean, &["pinned"])),
    ];
    Manifest { routes, frames }
}

pub fn get() -> &'static Manifest {
    static MANIFEST: OnceLock<Manifest> = OnceLock::new();
    MANIFEST.get_or_init(build)
}

fn is_parameter(segment: &str) -> bool {
    segment.len() > 2 && segment.starts_with('{') && segment.ends_with('}')
}

/// The fields of the route a request reaches, or `None` when v10 changes nothing there.
/// `path` is the request path without its query. A template parameter matches one
/// non-empty segment. When two templates match, the one with more literal text wins,
/// as in `v10_shapes._route`.
pub fn route(method: &str, path: &str) -> Option<&'static [Field]> {
    let path = path.split_once('?').map_or(path, |(head, _)| head);
    let mut best: Option<(usize, &'static Route)> = None;
    for route in &get().routes {
        if !route.method.eq_ignore_ascii_case(method) {
            continue;
        }
        if route.template == path {
            return Some(&route.fields);
        }
        let mut template = route.template.split('/');
        let mut concrete = path.split('/');
        let mut literal = 0;
        let matched = loop {
            match (template.next(), concrete.next()) {
                (None, None) => break true,
                (Some(want), Some(got)) if is_parameter(want) => {
                    if got.is_empty() {
                        break false;
                    }
                }
                (Some(want), Some(got)) if want == got => literal += want.len() + 1,
                _ => break false,
            }
        };
        if matched && best.is_none_or(|(score, _)| literal > score) {
            best = Some((literal, route));
        }
    }
    best.map(|(_, route)| route.fields.as_slice())
}

/// The fields of a WebSocket frame type. Control frames have none.
pub fn frame(kind: &str) -> &'static [Field] {
    get()
        .frames
        .iter()
        .find(|(name, _)| *name == kind)
        .map_or(&[], |(_, fields)| fields.as_slice())
}

/// Every listed field as (method, route or frame, field, kind), as the document's table writes them.
pub fn rows() -> Vec<(String, String, String, &'static str)> {
    let manifest = get();
    let routes = manifest.routes.iter().flat_map(|route| {
        route.fields.iter().map(move |field| {
            (
                route.method.to_owned(),
                route.template.to_owned(),
                field.label(),
                field.kind.name(),
            )
        })
    });
    let frames = manifest.frames.iter().flat_map(|(kind, fields)| {
        fields.iter().map(move |field| {
            (
                "WS".to_owned(),
                format!("/ws/updates {kind}"),
                field.label(),
                field.kind.name(),
            )
        })
    });
    routes.chain(frames).collect()
}
