CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE TABLE accounts (
	id SERIAL NOT NULL, 
	label VARCHAR(255), 
	telegram_user_id BIGINT, 
	PRIMARY KEY (id)
);
CREATE TABLE app_settings (
	key VARCHAR(255) NOT NULL, 
	value TEXT NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (key)
);
CREATE TABLE avatar_history (
	id SERIAL NOT NULL, 
	account_id INTEGER NOT NULL, 
	chat_id BIGINT NOT NULL, 
	photo_id BIGINT, 
	seen_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	PRIMARY KEY (id)
);
CREATE INDEX ix_avatar_history_account_chat_seen ON avatar_history (account_id, chat_id, seen_at);
CREATE TABLE chat_folders (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	id INTEGER NOT NULL, 
	title VARCHAR(255) NOT NULL, 
	emoticon VARCHAR(50), 
	sort_order INTEGER DEFAULT '0' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (account_id, id)
);
CREATE TABLE chats (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	id BIGINT NOT NULL, 
	ref VARCHAR(22) NOT NULL, 
	type VARCHAR(50) NOT NULL, 
	title VARCHAR(255), 
	username VARCHAR(255), 
	first_name VARCHAR(255), 
	last_name VARCHAR(255), 
	phone VARCHAR(50), 
	description TEXT, 
	participants_count INTEGER, 
	is_forum INTEGER DEFAULT '0' NOT NULL, 
	is_archived INTEGER DEFAULT '0' NOT NULL, 
	last_synced_message_id BIGINT NOT NULL, 
	avatar_photo_id BIGINT, 
	account_deleted_at TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (account_id, id), 
	CONSTRAINT uq_chats_ref UNIQUE (ref)
);
CREATE INDEX idx_chats_username ON chats (username);
CREATE TABLE custom_emoji (
	document_id BIGINT NOT NULL, 
	file_name VARCHAR(64), 
	mime_type VARCHAR(100), 
	width INTEGER, 
	height INTEGER, 
	alt VARCHAR(64), 
	text_color INTEGER DEFAULT '0' NOT NULL, 
	downloaded INTEGER DEFAULT '0' NOT NULL, 
	skip_reason VARCHAR(16), 
	attempts INTEGER DEFAULT '0' NOT NULL, 
	first_seen TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	download_date TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (document_id)
);
CREATE TABLE media_transcripts (
	id SERIAL NOT NULL, 
	account_id INTEGER NOT NULL, 
	media_id VARCHAR(255) NOT NULL, 
	content_hash VARCHAR(64), 
	idempotency_key VARCHAR(64), 
	source VARCHAR(16), 
	engine_name VARCHAR(255), 
	engine_version VARCHAR(255), 
	preset VARCHAR(16), 
	models TEXT, 
	language VARCHAR(16), 
	language_confidence FLOAT, 
	text TEXT, 
	words TEXT, 
	segments TEXT, 
	confidence FLOAT, 
	duration_s FLOAT, 
	job_id VARCHAR(255), 
	status VARCHAR(16) NOT NULL, 
	error TEXT, 
	requested_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	completed_at TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	job_stored_at TIMESTAMP WITHOUT TIME ZONE, 
	copied_from_id INTEGER, 
	diarize BOOLEAN, 
	options_tag VARCHAR(16), 
	PRIMARY KEY (id)
);
CREATE UNIQUE INDEX uq_media_transcripts_open ON media_transcripts (account_id, media_id) WHERE status IN ('queued', 'running');
CREATE UNIQUE INDEX uq_media_transcripts_account_media_job ON media_transcripts (account_id, media_id, job_id);
CREATE INDEX ix_media_transcripts_idempotency_key ON media_transcripts (idempotency_key);
CREATE INDEX ix_media_transcripts_status ON media_transcripts (status);
CREATE INDEX ix_media_transcripts_account_media ON media_transcripts (account_id, media_id);
CREATE TABLE metadata (
	key VARCHAR(255) NOT NULL, 
	value TEXT, 
	PRIMARY KEY (key)
);
CREATE TABLE push_subscriptions (
	id SERIAL NOT NULL, 
	endpoint TEXT NOT NULL, 
	p256dh VARCHAR(255) NOT NULL, 
	auth VARCHAR(255) NOT NULL, 
	chat_id BIGINT, 
	username VARCHAR(255), 
	allowed_chat_ids TEXT, 
	allowed_accounts TEXT, 
	allowed_chat_refs TEXT, 
	user_agent VARCHAR(500), 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	last_used_at TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (id), 
	UNIQUE (endpoint)
);
CREATE INDEX idx_push_sub_username ON push_subscriptions (username);
CREATE INDEX idx_push_sub_chat ON push_subscriptions (chat_id);
CREATE TABLE users (
	id BIGINT NOT NULL, 
	username VARCHAR(255), 
	first_name VARCHAR(255), 
	last_name VARCHAR(255), 
	phone VARCHAR(50), 
	is_bot INTEGER NOT NULL, 
	account_deleted_at TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);
CREATE INDEX idx_users_username ON users (username);
CREATE TABLE viewer_accounts (
	id SERIAL NOT NULL, 
	username VARCHAR(255) NOT NULL, 
	password_hash VARCHAR(128) NOT NULL, 
	salt VARCHAR(64) NOT NULL, 
	allowed_chat_ids TEXT, 
	allowed_accounts TEXT, 
	allowed_chat_refs TEXT, 
	is_active INTEGER DEFAULT '1' NOT NULL, 
	no_download INTEGER DEFAULT '0' NOT NULL, 
	created_by VARCHAR(255), 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	UNIQUE (username)
);
CREATE TABLE viewer_audit_log (
	id SERIAL NOT NULL, 
	username VARCHAR(255) NOT NULL, 
	role VARCHAR(20) NOT NULL, 
	action VARCHAR(100) NOT NULL, 
	endpoint VARCHAR(255), 
	chat_id BIGINT, 
	ip_address VARCHAR(45), 
	user_agent TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);
CREATE INDEX idx_audit_log_created ON viewer_audit_log (created_at);
CREATE INDEX idx_audit_log_username ON viewer_audit_log (username);
CREATE TABLE viewer_sessions (
	token VARCHAR(64) NOT NULL, 
	username VARCHAR(255) NOT NULL, 
	role VARCHAR(20) NOT NULL, 
	allowed_chat_ids TEXT, 
	allowed_accounts TEXT, 
	allowed_chat_refs TEXT, 
	no_download INTEGER DEFAULT '0' NOT NULL, 
	source_token_id INTEGER, 
	created_at FLOAT NOT NULL, 
	last_accessed FLOAT NOT NULL, 
	PRIMARY KEY (token)
);
CREATE INDEX idx_viewer_sessions_created_at ON viewer_sessions (created_at);
CREATE INDEX idx_viewer_sessions_username ON viewer_sessions (username);
CREATE INDEX idx_viewer_sessions_source_token ON viewer_sessions (source_token_id);
CREATE TABLE viewer_tokens (
	id SERIAL NOT NULL, 
	label VARCHAR(255), 
	token_hash VARCHAR(128) NOT NULL, 
	token_salt VARCHAR(64) NOT NULL, 
	created_by VARCHAR(255) NOT NULL, 
	allowed_chat_ids TEXT NOT NULL, 
	allowed_accounts TEXT, 
	allowed_chat_refs TEXT, 
	is_revoked INTEGER DEFAULT '0' NOT NULL, 
	no_download INTEGER DEFAULT '0' NOT NULL, 
	expires_at TIMESTAMP WITHOUT TIME ZONE, 
	last_used_at TIMESTAMP WITHOUT TIME ZONE, 
	use_count INTEGER DEFAULT '0' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	UNIQUE (token_hash)
);
CREATE INDEX idx_viewer_tokens_is_revoked ON viewer_tokens (is_revoked);
CREATE INDEX idx_viewer_tokens_created_by ON viewer_tokens (created_by);
CREATE TABLE chat_folder_members (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	folder_id INTEGER NOT NULL, 
	chat_id BIGINT NOT NULL, 
	PRIMARY KEY (account_id, folder_id, chat_id), 
	CONSTRAINT fk_folder_members_folder FOREIGN KEY(account_id, folder_id) REFERENCES chat_folders (account_id, id) ON DELETE CASCADE, 
	CONSTRAINT fk_folder_members_chat FOREIGN KEY(account_id, chat_id) REFERENCES chats (account_id, id) ON DELETE CASCADE
);
CREATE INDEX idx_folder_members_folder ON chat_folder_members (folder_id);
CREATE INDEX idx_folder_members_chat ON chat_folder_members (chat_id);
CREATE TABLE forum_topics (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	id BIGINT NOT NULL, 
	chat_id BIGINT NOT NULL, 
	title VARCHAR(500) NOT NULL, 
	icon_color INTEGER, 
	icon_emoji_id BIGINT, 
	icon_emoji VARCHAR(32), 
	is_closed INTEGER DEFAULT '0' NOT NULL, 
	is_pinned INTEGER DEFAULT '0' NOT NULL, 
	is_hidden INTEGER DEFAULT '0' NOT NULL, 
	date TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (account_id, chat_id, id), 
	CONSTRAINT fk_forum_topics_chat FOREIGN KEY(account_id, chat_id) REFERENCES chats (account_id, id) ON DELETE CASCADE
);
CREATE INDEX idx_forum_topics_chat ON forum_topics (chat_id);
CREATE TABLE messages (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	id BIGINT NOT NULL, 
	chat_id BIGINT NOT NULL, 
	sender_id BIGINT, 
	sender_name TEXT, 
	date TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	text TEXT, 
	reply_to_msg_id BIGINT, 
	reply_to_top_id BIGINT, 
	reply_to_text TEXT, 
	forward_from_id BIGINT, 
	edit_date TIMESTAMP WITHOUT TIME ZONE, 
	edit_hide INTEGER, 
	raw_data TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	is_outgoing INTEGER NOT NULL, 
	is_pinned INTEGER NOT NULL, 
	is_deleted INTEGER DEFAULT '0' NOT NULL, 
	deleted_at TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (account_id, chat_id, id), 
	CONSTRAINT fk_messages_chat FOREIGN KEY(account_id, chat_id) REFERENCES chats (account_id, id)
);
CREATE INDEX idx_messages_chat_date_desc ON messages (chat_id, date DESC);
CREATE INDEX idx_messages_topic ON messages (chat_id, account_id, reply_to_top_id, date);
CREATE INDEX idx_messages_account_msgid ON messages (account_id, id);
CREATE INDEX idx_messages_chat_pinned ON messages (chat_id, is_pinned);
CREATE INDEX idx_messages_sender_id ON messages (sender_id);
CREATE INDEX idx_messages_created_at ON messages (created_at);
CREATE INDEX idx_messages_chat_id_id ON messages (chat_id, id);
CREATE INDEX idx_messages_reply_to ON messages (chat_id, reply_to_msg_id);
CREATE INDEX idx_messages_date ON messages (date);
CREATE INDEX idx_messages_deleted_at ON messages (deleted_at);
CREATE TABLE sync_status (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	chat_id BIGINT NOT NULL, 
	last_message_id BIGINT NOT NULL, 
	last_sync_date TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	message_count INTEGER NOT NULL, 
	full_sync_cursor BIGINT, 
	full_sync_completed_at TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (account_id, chat_id), 
	CONSTRAINT fk_sync_status_chat FOREIGN KEY(account_id, chat_id) REFERENCES chats (account_id, id)
);
CREATE TABLE media (
	account_id INTEGER DEFAULT '1' NOT NULL, 
	id VARCHAR(255) NOT NULL, 
	message_id BIGINT, 
	chat_id BIGINT, 
	type VARCHAR(50), 
	file_path TEXT, 
	file_name VARCHAR(255), 
	file_size BIGINT, 
	mime_type VARCHAR(100), 
	width INTEGER, 
	height INTEGER, 
	duration INTEGER, 
	content_hash VARCHAR(64), 
	downloaded INTEGER NOT NULL, 
	download_attempts INTEGER DEFAULT '0' NOT NULL, 
	skip_reason VARCHAR(16), 
	download_date TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	telegram_file_id VARCHAR(32), 
	PRIMARY KEY (account_id, id), 
	CONSTRAINT fk_media_message FOREIGN KEY(account_id, message_id, chat_id) REFERENCES messages (account_id, id, chat_id) ON DELETE CASCADE
);
CREATE INDEX idx_media_downloaded ON media (chat_id, downloaded);
CREATE INDEX idx_media_chat_type ON media (chat_id, type);
CREATE INDEX idx_media_gallery ON media (chat_id, downloaded, message_id, id);
CREATE INDEX idx_media_message ON media (message_id, chat_id);
CREATE INDEX idx_media_type ON media (type);
CREATE INDEX idx_media_content_hash ON media (content_hash);
CREATE TABLE media_versions (
	id SERIAL NOT NULL, 
	account_id INTEGER NOT NULL, 
	chat_id BIGINT NOT NULL, 
	message_id BIGINT NOT NULL, 
	media_id VARCHAR(255) NOT NULL, 
	type VARCHAR(50), 
	telegram_file_id VARCHAR(32), 
	file_path TEXT, 
	file_name VARCHAR(255), 
	file_size BIGINT, 
	mime_type VARCHAR(100), 
	width INTEGER, 
	height INTEGER, 
	duration INTEGER, 
	content_hash VARCHAR(64), 
	downloaded INTEGER NOT NULL, 
	download_date TIMESTAMP WITHOUT TIME ZONE, 
	skip_reason VARCHAR(16), 
	first_seen TIMESTAMP WITHOUT TIME ZONE, 
	date TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	captured_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	source VARCHAR(16), 
	PRIMARY KEY (id), 
	CONSTRAINT fk_media_versions_message FOREIGN KEY(account_id, message_id, chat_id) REFERENCES messages (account_id, id, chat_id) ON DELETE CASCADE, 
	CONSTRAINT uq_media_versions_media_id UNIQUE (account_id, media_id)
);
CREATE INDEX ix_media_versions_message ON media_versions (account_id, chat_id, message_id);
CREATE INDEX ix_media_versions_captured_at ON media_versions (captured_at);
CREATE TABLE message_snapshots (
	id SERIAL NOT NULL, 
	account_id INTEGER NOT NULL, 
	chat_id BIGINT NOT NULL, 
	message_id BIGINT NOT NULL, 
	kind VARCHAR(16) NOT NULL, 
	payload TEXT NOT NULL, 
	observed_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	source VARCHAR(16), 
	PRIMARY KEY (id), 
	CONSTRAINT fk_message_snapshots_message FOREIGN KEY(account_id, message_id, chat_id) REFERENCES messages (account_id, id, chat_id) ON DELETE CASCADE
);
CREATE INDEX ix_message_snapshots_observed_at ON message_snapshots (observed_at);
CREATE INDEX ix_message_snapshots_message ON message_snapshots (account_id, chat_id, message_id);
CREATE TABLE message_versions (
	id SERIAL NOT NULL, 
	account_id INTEGER DEFAULT '1' NOT NULL, 
	message_id BIGINT NOT NULL, 
	chat_id BIGINT NOT NULL, 
	text TEXT, 
	date TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	change_hash VARCHAR(64) NOT NULL, 
	captured_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	entities TEXT, 
	source VARCHAR(16), 
	rich_message TEXT, 
	PRIMARY KEY (id), 
	CONSTRAINT fk_message_versions_message FOREIGN KEY(account_id, message_id, chat_id) REFERENCES messages (account_id, id, chat_id) ON DELETE CASCADE, 
	CONSTRAINT uq_message_versions_change_hash UNIQUE (account_id, change_hash)
);
CREATE INDEX idx_message_versions_captured_at ON message_versions (captured_at);
CREATE INDEX idx_message_versions_message_date ON message_versions (chat_id, message_id, date);
CREATE INDEX idx_message_versions_message_captured ON message_versions (chat_id, message_id, captured_at);
CREATE TABLE reaction_history (
	id SERIAL NOT NULL, 
	account_id INTEGER NOT NULL, 
	chat_id BIGINT NOT NULL, 
	message_id BIGINT NOT NULL, 
	emoji VARCHAR(50) NOT NULL, 
	count INTEGER NOT NULL, 
	previous_count INTEGER, 
	observed_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	source VARCHAR(16), 
	PRIMARY KEY (id), 
	CONSTRAINT fk_reaction_history_message FOREIGN KEY(account_id, message_id, chat_id) REFERENCES messages (account_id, id, chat_id) ON DELETE CASCADE
);
CREATE INDEX ix_reaction_history_observed_at ON reaction_history (observed_at);
CREATE INDEX ix_reaction_history_taken_back ON reaction_history (observed_at) WHERE count < previous_count;
CREATE INDEX ix_reaction_history_message ON reaction_history (account_id, chat_id, message_id);
CREATE TABLE reactions (
	id SERIAL NOT NULL, 
	account_id INTEGER DEFAULT '1' NOT NULL, 
	message_id BIGINT NOT NULL, 
	chat_id BIGINT NOT NULL, 
	emoji VARCHAR(50) NOT NULL, 
	user_id BIGINT, 
	count INTEGER NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	removed_at TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (id), 
	CONSTRAINT fk_reaction_message FOREIGN KEY(account_id, message_id, chat_id) REFERENCES messages (account_id, id, chat_id), 
	CONSTRAINT uq_reaction UNIQUE (account_id, message_id, chat_id, emoji, user_id), 
	CONSTRAINT fk_reactions_user FOREIGN KEY(user_id) REFERENCES users (id) ON DELETE SET NULL
);
CREATE INDEX idx_reactions_chat_message ON reactions (chat_id, message_id);
CREATE INDEX idx_reactions_message ON reactions (message_id, chat_id);
CREATE INDEX idx_reactions_user ON reactions (user_id);

ALTER TABLE messages ADD COLUMN text_search tsvector
  GENERATED ALWAYS AS (to_tsvector('simple', coalesce(text, ''))) STORED;
CREATE INDEX idx_messages_text_search ON messages USING GIN (text_search);

ALTER TABLE media_transcripts ADD COLUMN text_search tsvector
  GENERATED ALWAYS AS (to_tsvector('simple', coalesce(text, ''))) STORED;
CREATE INDEX idx_media_transcripts_text_search ON media_transcripts USING GIN (text_search);
