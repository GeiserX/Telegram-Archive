//! SQL shared by timeline pages and chat-scoped tag scans.

// Metadata-only media kinds: they have a viewer chip but no file, so they
// never hold the viewer filter.
pub const METADATA_ONLY_MEDIA_TYPES: &[&str] = &[
    "contact",
    "geo",
    "poll",
    "venue",
    "dice",
    "invoice",
    "story",
    "giveaway",
    "giveaway_results",
    "geo_live",
    "game",
    "unsupported",
];

#[derive(Clone, Copy)]
pub enum JsonDialect {
    Sqlite,
    /// PostgreSQL 16 or newer: `pg_input_is_valid` tests a cast without
    /// raising.
    Postgres,
    /// Older PostgreSQL has no non-raising validity test in plain SQL.
    PostgresLegacy,
}

/// A service message is one whose `raw_data` holds valid JSON with a
/// non-empty string `action_type` (`chat_joined_by_request`,
/// `chat_add_user`, ...), the same rule as the viewer's `serviceActionType`.
/// A missing `raw_data`, an object without the key, a null, empty or
/// non-string value and malformed text all stay visible. The validity test is
/// the CASE condition, so a malformed row is never parsed and cannot fail the
/// page; a NULL result keeps the row. No user input is part of this SQL.
pub fn service_message_filter_clause(dialect: JsonDialect) -> &'static str {
    match dialect {
        // json_type reports a JSON string as 'text'.
        JsonDialect::Sqlite => {
            "(CASE WHEN json_valid(m.raw_data) \
             THEN json_type(m.raw_data, '$.action_type') = 'text' \
              AND json_extract(m.raw_data, '$.action_type') <> '' END) IS NOT TRUE"
        }
        JsonDialect::Postgres => {
            "(CASE WHEN pg_input_is_valid(m.raw_data, 'jsonb') \
             THEN jsonb_typeof(m.raw_data::jsonb -> 'action_type') = 'string' \
              AND (m.raw_data::jsonb ->> 'action_type') <> '' END) IS NOT TRUE"
        }
        // Without a safe cast, one malformed row would fail the whole page.
        // Keep every row visible rather than guess from the text.
        JsonDialect::PostgresLegacy => "TRUE",
    }
}

/// Placeholders for the configured cap and metadata-only types, with media aliased as md.
pub fn actionable_pending_media(cap: &str, kinds: &str) -> String {
    format!(
        "md.downloaded = 0 AND md.skip_reason IS NULL AND COALESCE(md.download_attempts, 0) < {cap} \
         AND md.type NOT IN ({kinds})"
    )
}

/// Exclude messages that still have at least one actionable pending attachment.
pub fn exclude_pending(predicate: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM media md \
         WHERE md.account_id = m.account_id AND md.chat_id = m.chat_id \
           AND md.message_id = m.id AND {predicate})"
    )
}
