-- 013 for unstamped archives. The estimate can rest on one converted row, so
-- repair each stale row and leave rows that already hold the new folder.
UPDATE media SET file_path = replace(file_path,
    '/' || CAST(CASE WHEN chat_id < -1000000000000 THEN -(chat_id + 1000000000000)
                     ELSE -chat_id END AS TEXT) || '/',
    '/' || CAST(chat_id AS TEXT) || '/')
WHERE chat_id < 0 AND file_path IS NOT NULL
  AND file_path LIKE '%/' || CAST(CASE WHEN chat_id < -1000000000000
        THEN -(chat_id + 1000000000000) ELSE -chat_id END AS TEXT) || '/%'
  AND file_path NOT LIKE '%/' || CAST(chat_id AS TEXT) || '/%';
