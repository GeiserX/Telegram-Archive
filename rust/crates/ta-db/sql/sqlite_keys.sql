SELECT s.name, group_concat(f."from" ORDER BY f.seq), f."table", group_concat(f."to" ORDER BY f.seq)
FROM main.sqlite_schema s JOIN pragma_foreign_key_list(s.name,'main') f
WHERE s.type='table' GROUP BY s.name, f.id
UNION ALL
SELECT s.name, group_concat(c.name || CASE WHEN upper(coalesce(c.coll,'')) = 'BINARY' THEN '' ELSE ' COLLATE ' || coalesce(c.coll,'?') END ORDER BY c.seqno), '', ''
FROM main.sqlite_schema s JOIN pragma_index_list(s.name,'main') i JOIN pragma_index_xinfo(i.name,'main') c
WHERE s.type='table' AND i.origin='u' AND NOT i.partial AND c.key GROUP BY s.name, i.name
