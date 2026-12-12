SELECT t.relname::text, string_agg(a.attname::text, ',' ORDER BY n),
       coalesce(p.relname::text,''), coalesce(string_agg(b.attname::text, ',' ORDER BY n),''),
       k.convalidated
FROM pg_constraint k JOIN pg_class t ON t.oid=k.conrelid
CROSS JOIN LATERAL generate_subscripts(k.conkey,1) n
JOIN pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.conkey[n]
LEFT JOIN pg_class p ON p.oid=k.confrelid
LEFT JOIN pg_attribute b ON b.attrelid=p.oid AND b.attnum=k.confkey[n]
WHERE t.relnamespace=current_schema()::regnamespace AND k.contype IN ('u','f')
GROUP BY t.relname,k.oid,k.convalidated,p.relname
