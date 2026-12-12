CREATE INDEX IF NOT EXISTS ix_avatar_history_account_chat_seen ON avatar_history (account_id, chat_id, seen_at);

CREATE INDEX IF NOT EXISTS idx_chats_username ON chats (username);

CREATE INDEX IF NOT EXISTS ix_media_transcripts_account_media ON media_transcripts (account_id, media_id);

CREATE INDEX IF NOT EXISTS ix_media_transcripts_idempotency_key ON media_transcripts (idempotency_key);

CREATE INDEX IF NOT EXISTS ix_media_transcripts_status ON media_transcripts (status);

CREATE UNIQUE INDEX IF NOT EXISTS uq_media_transcripts_account_media_job ON media_transcripts (account_id, media_id, job_id);

CREATE UNIQUE INDEX IF NOT EXISTS uq_media_transcripts_open ON media_transcripts (account_id, media_id) WHERE status IN ('queued', 'running');

CREATE INDEX IF NOT EXISTS idx_push_sub_chat ON push_subscriptions (chat_id);

CREATE INDEX IF NOT EXISTS idx_push_sub_username ON push_subscriptions (username);

CREATE INDEX IF NOT EXISTS idx_users_username ON users (username);

CREATE INDEX IF NOT EXISTS idx_audit_log_created ON viewer_audit_log (created_at);

CREATE INDEX IF NOT EXISTS idx_audit_log_username ON viewer_audit_log (username);

CREATE INDEX IF NOT EXISTS idx_viewer_sessions_created_at ON viewer_sessions (created_at);

CREATE INDEX IF NOT EXISTS idx_viewer_sessions_source_token ON viewer_sessions (source_token_id);

CREATE INDEX IF NOT EXISTS idx_viewer_sessions_username ON viewer_sessions (username);

CREATE INDEX IF NOT EXISTS idx_viewer_tokens_created_by ON viewer_tokens (created_by);

CREATE INDEX IF NOT EXISTS idx_viewer_tokens_is_revoked ON viewer_tokens (is_revoked);

CREATE INDEX IF NOT EXISTS idx_folder_members_chat ON chat_folder_members (chat_id);

CREATE INDEX IF NOT EXISTS idx_folder_members_folder ON chat_folder_members (folder_id);

CREATE INDEX IF NOT EXISTS idx_forum_topics_chat ON forum_topics (chat_id);

CREATE INDEX IF NOT EXISTS idx_messages_account_msgid ON messages (account_id, id);

CREATE INDEX IF NOT EXISTS idx_messages_chat_date_desc ON messages (chat_id, date DESC);

CREATE INDEX IF NOT EXISTS idx_messages_chat_id_id ON messages (chat_id, id);

CREATE INDEX IF NOT EXISTS idx_messages_chat_pinned ON messages (chat_id, is_pinned);

CREATE INDEX IF NOT EXISTS idx_messages_created_at ON messages (created_at);

CREATE INDEX IF NOT EXISTS idx_messages_date ON messages (date);

CREATE INDEX IF NOT EXISTS idx_messages_deleted_at ON messages (deleted_at);

CREATE INDEX IF NOT EXISTS idx_messages_reply_to ON messages (chat_id, reply_to_msg_id);

CREATE INDEX IF NOT EXISTS idx_messages_sender_id ON messages (sender_id);

CREATE INDEX IF NOT EXISTS idx_messages_topic ON messages (chat_id, account_id, reply_to_top_id, date);

CREATE INDEX IF NOT EXISTS idx_media_chat_type ON media (chat_id, type);

CREATE INDEX IF NOT EXISTS idx_media_content_hash ON media (content_hash);

CREATE INDEX IF NOT EXISTS idx_media_downloaded ON media (chat_id, downloaded);

CREATE INDEX IF NOT EXISTS idx_media_gallery ON media (chat_id, downloaded, message_id, id);

CREATE INDEX IF NOT EXISTS idx_media_message ON media (message_id, chat_id);

CREATE INDEX IF NOT EXISTS idx_media_type ON media (type);

CREATE INDEX IF NOT EXISTS ix_media_versions_captured_at ON media_versions (captured_at);

CREATE INDEX IF NOT EXISTS ix_media_versions_message ON media_versions (account_id, chat_id, message_id);

CREATE INDEX IF NOT EXISTS ix_message_snapshots_message ON message_snapshots (account_id, chat_id, message_id);

CREATE INDEX IF NOT EXISTS ix_message_snapshots_observed_at ON message_snapshots (observed_at);

CREATE INDEX IF NOT EXISTS idx_message_versions_captured_at ON message_versions (captured_at);

CREATE INDEX IF NOT EXISTS idx_message_versions_message_captured ON message_versions (chat_id, message_id, captured_at);

CREATE INDEX IF NOT EXISTS idx_message_versions_message_date ON message_versions (chat_id, message_id, date);

CREATE INDEX IF NOT EXISTS ix_reaction_history_message ON reaction_history (account_id, chat_id, message_id);

CREATE INDEX IF NOT EXISTS ix_reaction_history_observed_at ON reaction_history (observed_at);

CREATE INDEX IF NOT EXISTS ix_reaction_history_taken_back ON reaction_history (observed_at) WHERE count < previous_count;

CREATE INDEX IF NOT EXISTS idx_reactions_chat_message ON reactions (chat_id, message_id);

CREATE INDEX IF NOT EXISTS idx_reactions_message ON reactions (message_id, chat_id);

CREATE INDEX IF NOT EXISTS idx_reactions_user ON reactions (user_id);
