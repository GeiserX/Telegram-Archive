-- 013. Replace whole folder components, including every occurrence.
UPDATE media SET file_path = replace(file_path,
    '/' || CAST(CASE WHEN chat_id < -1000000000000 THEN -(chat_id + 1000000000000)
                     ELSE -chat_id END AS TEXT) || '/',
    '/' || CAST(chat_id AS TEXT) || '/')
WHERE chat_id < 0 AND file_path IS NOT NULL;
