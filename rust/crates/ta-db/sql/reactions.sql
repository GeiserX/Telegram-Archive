-- 037. Count live rows if any remain. Otherwise reconstruct the last
-- positive count, then record the latest removal as a separate observation.
WITH baseline AS (
    SELECT r.account_id, r.chat_id, r.message_id, r.emoji,
           CASE WHEN SUM(CASE WHEN r.removed_at IS NULL THEN 1 ELSE 0 END) > 0
                THEN SUM(CASE WHEN r.removed_at IS NULL THEN r.count ELSE 0 END)
                ELSE SUM(CASE WHEN r.count > 0 THEN r.count ELSE 1 END)
           END AS total,
           MIN(COALESCE(r.created_at, r.removed_at, CURRENT_TIMESTAMP)) AS observed
    FROM reactions r
    WHERE NOT EXISTS (
        SELECT 1 FROM reaction_history h
        WHERE h.account_id = r.account_id AND h.chat_id = r.chat_id
          AND h.message_id = r.message_id AND h.emoji = r.emoji
    )
    GROUP BY r.account_id, r.chat_id, r.message_id, r.emoji
)
INSERT INTO reaction_history (account_id, chat_id, message_id, emoji, count, observed_at, source)
SELECT account_id, chat_id, message_id, emoji,
       CASE WHEN total > 0 THEN total ELSE 1 END, observed, 'baseline'
FROM baseline;

INSERT INTO reaction_history (account_id, chat_id, message_id, emoji, count, previous_count, observed_at, source)
SELECT r.account_id, r.chat_id, r.message_id, r.emoji, 0,
       SUM(CASE WHEN r.count > 0 THEN r.count ELSE 1 END), MAX(r.removed_at), 'baseline'
FROM reactions r
WHERE NOT EXISTS (
    SELECT 1 FROM reaction_history h
    WHERE h.account_id = r.account_id AND h.chat_id = r.chat_id
      AND h.message_id = r.message_id AND h.emoji = r.emoji
      AND (h.source IS NULL OR h.source <> 'baseline' OR h.count = 0)
)
GROUP BY r.account_id, r.chat_id, r.message_id, r.emoji
HAVING SUM(CASE WHEN r.removed_at IS NULL THEN 1 ELSE 0 END) = 0;
