-- 005. Retain the old payload even if two messages share a media id.
INSERT INTO media (id, message_id, chat_id, type, file_path, downloaded, created_at)
SELECT media_id, id, chat_id, media_type, media_path,
       CASE WHEN media_path IS NOT NULL AND media_path <> '' THEN 1 ELSE 0 END, created_at
FROM messages WHERE media_id IS NOT NULL AND media_id <> ''
ON CONFLICT (id) DO NOTHING;

-- Pre-005 archives have no index on messages.media_id. Without this one,
-- every unlinked media row scans messages twice. Dropped before 005 ends.
CREATE INDEX _ta_normalize_media_id ON messages (media_id, id, chat_id);

UPDATE media SET (message_id,chat_id) = (
    SELECT id,chat_id FROM messages WHERE media_id = media.id LIMIT 1
) WHERE message_id IS NULL AND EXISTS (SELECT 1 FROM messages WHERE media_id = media.id);

DROP INDEX _ta_normalize_media_id;

CREATE TABLE _messages_media_backup AS
SELECT id, chat_id, media_type, media_id, media_path FROM messages
WHERE media_id IS NOT NULL AND media_id <> '';
