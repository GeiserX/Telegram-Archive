-- Link existing share push channels to the share link that minted their
-- owner name. The name is 'token:' and the label, or 'token:token:<id>'
-- without a label, cut to 255 characters. A channel gets an ID only when
-- exactly one link, revoked or not, mints its name and that link is
-- unrevoked. Otherwise it stays NULL: a revoked link's channel must not take
-- a live sibling's ID, so it counts as not live until its device subscribes
-- again.
UPDATE push_subscriptions SET source_token_id = (
    SELECT t.id FROM viewer_tokens t
    WHERE t.is_revoked = 0
      AND substr('token:' || CASE WHEN t.label IS NULL OR t.label = ''
          THEN 'token:' || CAST(t.id AS TEXT) ELSE t.label END, 1, 255) = push_subscriptions.username
)
WHERE source_token_id IS NULL
  AND username LIKE 'token:%'
  AND (
    SELECT COUNT(*) FROM viewer_tokens t
    WHERE substr('token:' || CASE WHEN t.label IS NULL OR t.label = ''
          THEN 'token:' || CAST(t.id AS TEXT) ELSE t.label END, 1, 255) = push_subscriptions.username
  ) = 1;
