CREATE TABLE alembic_version (
	version_num VARCHAR(32) NOT NULL,
	CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num)
);
CREATE TABLE metadata (
	"key" VARCHAR(255) NOT NULL,
	value TEXT,
	PRIMARY KEY ("key")
);
CREATE TABLE push_subscriptions (
	id INTEGER NOT NULL,
	endpoint TEXT NOT NULL,
	p256dh VARCHAR(255) NOT NULL,
	auth VARCHAR(255) NOT NULL,
	chat_id BIGINT,
	user_agent VARCHAR(500),
	created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	last_used_at DATETIME, username VARCHAR(255), allowed_chat_ids TEXT,
	PRIMARY KEY (id),
	UNIQUE (endpoint)
);
CREATE TABLE chat_folder_members (
	folder_id INTEGER NOT NULL,
	chat_id BIGINT NOT NULL,
	PRIMARY KEY (folder_id, chat_id),
	FOREIGN KEY(folder_id) REFERENCES chat_folders (id) ON DELETE CASCADE,
	FOREIGN KEY(chat_id) REFERENCES chats (id) ON DELETE CASCADE
);
CREATE TABLE message_versions (
	id INTEGER NOT NULL,
	message_id BIGINT NOT NULL,
	chat_id BIGINT NOT NULL,
	text TEXT,
	date DATETIME NOT NULL,
	change_hash VARCHAR(64) NOT NULL,
	captured_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT fk_message_versions_message FOREIGN KEY(message_id, chat_id) REFERENCES messages (id, chat_id) ON DELETE CASCADE,
	CONSTRAINT uq_message_versions_change_hash UNIQUE (change_hash)
);
CREATE TABLE "app_settings" (
	"key" VARCHAR(255) NOT NULL,
	value TEXT NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY ("key")
);
CREATE TABLE "chat_folders" (
	id INTEGER NOT NULL,
	title VARCHAR(255) NOT NULL,
	emoticon VARCHAR(50),
	sort_order INTEGER DEFAULT '0' NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id)
);
CREATE TABLE "chats" (
	id BIGINT NOT NULL,
	type VARCHAR(50) NOT NULL,
	title VARCHAR(255),
	username VARCHAR(255),
	first_name VARCHAR(255),
	last_name VARCHAR(255),
	phone VARCHAR(50),
	description TEXT,
	participants_count INTEGER,
	last_synced_message_id BIGINT NOT NULL,
	created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	updated_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	is_forum INTEGER DEFAULT '0' NOT NULL,
	is_archived INTEGER DEFAULT '0' NOT NULL,
	PRIMARY KEY (id)
);
CREATE TABLE "forum_topics" (
	id BIGINT NOT NULL,
	chat_id BIGINT NOT NULL,
	title VARCHAR(500) NOT NULL,
	icon_color INTEGER,
	icon_emoji_id BIGINT,
	icon_emoji VARCHAR(32),
	is_closed INTEGER DEFAULT '0' NOT NULL,
	is_pinned INTEGER DEFAULT '0' NOT NULL,
	is_hidden INTEGER DEFAULT '0' NOT NULL,
	date DATETIME,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id, chat_id),
	FOREIGN KEY(chat_id) REFERENCES chats (id) ON DELETE CASCADE
);
CREATE TABLE "media" (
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
	downloaded INTEGER NOT NULL,
	download_date DATETIME,
	created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	content_hash VARCHAR(64),
	download_attempts INTEGER DEFAULT '0' NOT NULL,
	PRIMARY KEY (id),
	CONSTRAINT fk_media_message FOREIGN KEY(message_id, chat_id) REFERENCES messages (id, chat_id) ON DELETE CASCADE
);
CREATE TABLE "messages" (
	id BIGINT NOT NULL,
	chat_id BIGINT NOT NULL,
	sender_id BIGINT,
	date DATETIME NOT NULL,
	text TEXT,
	reply_to_msg_id BIGINT,
	reply_to_text TEXT,
	forward_from_id BIGINT,
	edit_date DATETIME,
	raw_data TEXT,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	is_outgoing INTEGER NOT NULL,
	is_pinned INTEGER NOT NULL,
	reply_to_top_id BIGINT,
	is_deleted INTEGER DEFAULT '0' NOT NULL,
	deleted_at DATETIME,
	sender_name TEXT,
	PRIMARY KEY (id, chat_id),
	FOREIGN KEY(chat_id) REFERENCES chats (id)
);
CREATE TABLE "reactions" (
	id INTEGER NOT NULL,
	message_id BIGINT NOT NULL,
	chat_id BIGINT NOT NULL,
	emoji VARCHAR(50) NOT NULL,
	user_id BIGINT,
	count INTEGER NOT NULL,
	created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	removed_at DATETIME,
	PRIMARY KEY (id),
	CONSTRAINT uq_reaction UNIQUE (message_id, chat_id, emoji, user_id),
	CONSTRAINT fk_reaction_message FOREIGN KEY(message_id, chat_id) REFERENCES messages (id, chat_id),
	CONSTRAINT fk_reactions_user FOREIGN KEY(user_id) REFERENCES users (id) ON DELETE SET NULL
);
CREATE TABLE "sync_status" (
	chat_id BIGINT NOT NULL,
	last_message_id BIGINT NOT NULL,
	last_sync_date DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	message_count INTEGER NOT NULL,
	PRIMARY KEY (chat_id),
	FOREIGN KEY(chat_id) REFERENCES chats (id)
);
CREATE TABLE "users" (
	id BIGINT NOT NULL,
	username VARCHAR(255),
	first_name VARCHAR(255),
	last_name VARCHAR(255),
	phone VARCHAR(50),
	is_bot INTEGER NOT NULL,
	created_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	updated_at DATETIME DEFAULT CURRENT_TIMESTAMP NOT NULL,
	PRIMARY KEY (id)
);
CREATE TABLE "viewer_accounts" (
	id INTEGER NOT NULL,
	username VARCHAR(255) NOT NULL,
	password_hash VARCHAR(128) NOT NULL,
	salt VARCHAR(64) NOT NULL,
	allowed_chat_ids TEXT,
	is_active INTEGER DEFAULT '1' NOT NULL,
	created_by VARCHAR(255),
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	updated_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	no_download INTEGER DEFAULT '0' NOT NULL,
	PRIMARY KEY (id),
	UNIQUE (username)
);
CREATE TABLE "viewer_audit_log" (
	id INTEGER NOT NULL,
	username VARCHAR(255) NOT NULL,
	role VARCHAR(20) NOT NULL,
	action VARCHAR(100) NOT NULL,
	endpoint VARCHAR(255),
	chat_id BIGINT,
	ip_address VARCHAR(45),
	user_agent TEXT,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id)
);
CREATE TABLE "viewer_sessions" (
	token VARCHAR(64) NOT NULL,
	username VARCHAR(255) NOT NULL,
	role VARCHAR(20) NOT NULL,
	allowed_chat_ids TEXT,
	created_at FLOAT NOT NULL,
	last_accessed FLOAT NOT NULL,
	no_download INTEGER DEFAULT '0' NOT NULL,
	source_token_id INTEGER,
	PRIMARY KEY (token)
);
CREATE TABLE "viewer_tokens" (
	id INTEGER NOT NULL,
	label VARCHAR(255),
	token_hash VARCHAR(128) NOT NULL,
	token_salt VARCHAR(64) NOT NULL,
	created_by VARCHAR(255) NOT NULL,
	allowed_chat_ids TEXT NOT NULL,
	is_revoked INTEGER DEFAULT '0' NOT NULL,
	no_download INTEGER DEFAULT '0' NOT NULL,
	expires_at DATETIME,
	last_used_at DATETIME,
	use_count INTEGER DEFAULT '0' NOT NULL,
	created_at DATETIME DEFAULT (CURRENT_TIMESTAMP) NOT NULL,
	PRIMARY KEY (id),
	UNIQUE (token_hash)
);
INSERT INTO alembic_version VALUES ('021');
