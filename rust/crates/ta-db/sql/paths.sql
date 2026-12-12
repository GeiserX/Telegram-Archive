-- Revision 013. Walk path components to locate the chat directory.
-- Prefer a media or files directory over a coincidental ID in the root.
-- If the chat folder is marked already, never change a nested numeric folder.
WITH RECURSIVE parts(id, marked, old_id, prefix, rest, parent) AS (
    SELECT id, CAST(chat_id AS TEXT),
        CAST(CASE WHEN chat_id < -1000000000000 THEN -(chat_id + 1000000000000)
                  ELSE -chat_id END AS TEXT),
        CAST('' AS TEXT), CAST(file_path AS TEXT), CAST('' AS TEXT)
    FROM media WHERE chat_id < 0 AND file_path IS NOT NULL
    UNION ALL
    SELECT id, marked, old_id, prefix || substr(rest, 1, instr(rest, '/')),
        substr(rest, instr(rest, '/') + 1), substr(rest, 1, instr(rest, '/') - 1)
    FROM parts WHERE instr(rest, '/') > 0
), matches AS (
    SELECT id, marked, old_id, prefix, rest,
        row_number() OVER (PARTITION BY id ORDER BY
            CASE WHEN parent IN ('media', 'files') THEN 0 ELSE 1 END,
            CASE WHEN rest LIKE marked || '/%' THEN 0 ELSE 1 END,
            length(prefix)) AS priority
    FROM parts WHERE rest LIKE old_id || '/%' OR rest LIKE marked || '/%'
)
UPDATE media SET file_path = matches.prefix || matches.marked ||
    substr(matches.rest, length(matches.old_id) + 1)
FROM matches WHERE media.id = matches.id AND matches.priority = 1
    AND matches.rest LIKE matches.old_id || '/%';
