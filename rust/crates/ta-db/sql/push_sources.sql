-- Link existing share push channels to the share link that minted their
-- owner name, when exactly one unrevoked link mints that name. The name is
-- 'token:' and the label, or 'token:token:<id>' without a label, cut to 255
-- characters. A channel whose name several links mint stays NULL: it cannot
-- be attributed, so it counts as not live until its device subscribes again.
UPDATE push_subscriptions SET source_token_id = (
    SELECT MIN(t.id) FROM viewer_tokens t
    WHERE t.is_revoked = 0
      AND substr('token:' || CASE WHEN t.label IS NULL OR t.label = ''
          THEN 'token:' || CAST(t.id AS TEXT) ELSE t.label END, 1, 255) = push_subscriptions.username
)
WHERE source_token_id IS NULL
  AND username LIKE 'token:%'
  AND (
    SELECT COUNT(*) FROM viewer_tokens t
    WHERE t.is_revoked = 0
      AND substr('token:' || CASE WHEN t.label IS NULL OR t.label = ''
          THEN 'token:' || CAST(t.id AS TEXT) ELSE t.label END, 1, 255) = push_subscriptions.username
  ) = 1;
