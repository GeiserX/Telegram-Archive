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

CREATE TABLE chat_folders (
    account_id INTEGER DEFAULT '1' NOT NULL,
    id INTEGER NOT NULL,
    ref VARCHAR(22),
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

CREATE TABLE chat_folder_members (
    account_id INTEGER DEFAULT '1' NOT NULL,
    folder_id INTEGER NOT NULL,
    chat_id BIGINT NOT NULL,
    PRIMARY KEY (account_id, folder_id, chat_id),
    CONSTRAINT fk_folder_members_folder FOREIGN KEY(account_id, folder_id) REFERENCES chat_folders (account_id, id) ON DELETE CASCADE,
    CONSTRAINT fk_folder_members_chat FOREIGN KEY(account_id, chat_id) REFERENCES chats (account_id, id) ON DELETE CASCADE
);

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
