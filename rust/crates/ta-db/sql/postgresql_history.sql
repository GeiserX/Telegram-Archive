CREATE TABLE IF NOT EXISTS avatar_history (
    id SERIAL NOT NULL,
    account_id INTEGER NOT NULL,
    chat_id BIGINT NOT NULL,
    photo_id BIGINT,
    seen_at TIMESTAMP WITHOUT TIME ZONE NOT NULL,
    PRIMARY KEY (id)
);

CREATE TABLE IF NOT EXISTS custom_emoji (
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

CREATE TABLE IF NOT EXISTS media_transcripts (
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

CREATE TABLE IF NOT EXISTS media_versions (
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

CREATE TABLE IF NOT EXISTS message_snapshots (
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

CREATE TABLE IF NOT EXISTS reaction_history (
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
