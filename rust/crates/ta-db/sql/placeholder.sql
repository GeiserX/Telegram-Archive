-- 022. Parent rows lost during group renumbering or a bulk restore.
INSERT INTO chats (id, type, title, last_synced_message_id, created_at, updated_at)
SELECT chat_id, CASE WHEN chat_id < -1000000000000 THEN 'supergroup'
                     WHEN chat_id < 0 THEN 'group' ELSE 'private' END,
       '', 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP
FROM ({sources}) missing
WHERE chat_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM chats WHERE id = missing.chat_id);
