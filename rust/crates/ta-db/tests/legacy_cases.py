"""Synthetic differential fixtures. Only the test oracle imports Python migrations."""

import json

import sqlalchemy as sa

# Include every stamped schema, all detectable rungs, and 021 without a
# stamp (which must fall back to 018 and replay the data-only cleanup).
LEGACY = {f"legacy{i:03}": i for i in range(1, 22)}
LEGACY.update({f"unstamped{i:03}": i for i in range(2, 19)})
LEGACY["unstamped021"] = 21


def prepare(url, rev, unstamped, upgrade):
    upgrade(url, f"{rev:03}")
    engine = sa.create_engine(url)
    with engine.begin() as conn:
        query = conn.exec_driver_sql
        query("INSERT INTO chats (id,type,last_synced_message_id) VALUES (-1000000000042,'group',7)")
        pinned, flag = (",is_pinned", ",1") if rev >= 4 else ("", "")
        query(f"""INSERT INTO messages (id,chat_id,date,text,is_outgoing,raw_data{pinned})
            VALUES (7,-1000000000042,'2020-01-01 00:00:00','orchard',1,'broken'{flag}),
                   (8,-1000000000042,'2020-01-01 00:00:00','phantom',0,'{{"action_type": "user_left"}}'{flag})""")
        query("""INSERT INTO reactions (message_id,chat_id,emoji,count,created_at)
            VALUES (7,-1000000000042,'custom_73',2,'2020-01-01 00:00:00')""")
        query("INSERT INTO metadata VALUES ('cached_stats','x'), ('stats_calculated_at','y'), ('keep','z')")
        if rev < 5:
            query("UPDATE messages SET media_id='m',media_type='photo',media_path='files/42/a' WHERE id=7")
        else:
            folder = "42" if rev < 13 else "-1000000000042"
            query(f"""INSERT INTO media (id,message_id,chat_id,type,file_path,downloaded)
                      VALUES ('m',7,-1000000000042,'photo','files/{folder}/a',1)""")
        if rev >= 7:
            query("""INSERT INTO viewer_accounts (username,password_hash,salt,allowed_chat_ids)
                VALUES ('sample','a','b','[-1000000000042, 0]'),('bad','x','y','malformed')""")
        if rev >= 10:
            query("""INSERT INTO viewer_tokens (token_hash,token_salt,created_by,allowed_chat_ids)
                  VALUES ('t','s','owner','[]')""")
            if rev < 21:
                query("UPDATE viewer_tokens SET is_revoked=NULL")
        if rev >= 15:
            query("""INSERT INTO message_versions(message_id,chat_id,date,change_hash,text)
                VALUES(7,-1000000000042,'2019-01-01 00:00:00','original','old')""")
        # Python never enforces SQLite keys, and bulk restores skip PostgreSQL
        # triggers, so archives hold rows whose parent is gone. 005 clears
        # unknown users once, 021 drops reactions only where it adds their
        # key, and 022 and 037 carry the rest forward.
        sqlite = url.startswith("sqlite")
        if not sqlite:
            query("SET LOCAL session_replication_role = replica")
        query("UPDATE reactions SET user_id=424242 WHERE message_id=7")
        if sqlite:
            query("""INSERT INTO reactions (message_id,chat_id,emoji,count,created_at)
                VALUES (99,-1000000000042,'x',1,'2020-01-01 00:00:00')""")
            if rev >= 5:
                query(f"""INSERT INTO media (id,message_id,chat_id,type,file_path,downloaded)
                          VALUES ('o',99,-1000000000042,'photo','files/{folder}/o',1)""")
            if rev >= 6:
                query("INSERT INTO chat_folder_members (folder_id,chat_id) VALUES (3,-1000000000042)")
        if unstamped:
            query("DROP TABLE alembic_version")
    engine.dispose()


def violations(url):
    """SQLite foreign key violations as sorted (table, parent) pairs."""
    if not url.startswith("sqlite"):
        return []
    engine = sa.create_engine(url)
    with engine.connect() as conn:
        found = sorted((table, parent) for table, _, parent, _ in conn.exec_driver_sql("PRAGMA foreign_key_check"))
    engine.dispose()
    return found


def rows(url):
    """Compare the stable payload, resolving random references back to chat ids."""
    engine = sa.create_engine(url)
    with engine.connect() as conn:
        query = conn.exec_driver_sql
        refs = dict(query("SELECT ref,id FROM chats WHERE account_id=1").all())
        assert len(refs) == 1 and all(len(ref) == 22 for ref in refs)
        result = [
            query(f"SELECT {columns} FROM {table} ORDER BY 1,2").all()
            for table, columns in [
                ("accounts", "id,label"),
                ("messages", "id,account_id,chat_id,date,text,is_outgoing,is_pinned,raw_data"),
                ("media", "id,account_id,message_id,chat_id,type,file_path,downloaded"),
                ("message_versions", "id,account_id,message_id,chat_id,date,text,change_hash"),
                ("reactions", "id,account_id,message_id,chat_id,emoji,count,user_id"),
                ("chat_folder_members", "folder_id,account_id,chat_id"),
                ("reaction_history", "message_id,account_id,chat_id,emoji,count"),
                ("metadata", "key,value"),
                ("viewer_tokens", "id,is_revoked,allowed_accounts,allowed_chat_refs"),
            ]
        ]
        result.append(
            [
                (name, accounts, [refs[ref] for ref in json.loads(grants)])
                for name, accounts, grants in query(
                    "SELECT username,allowed_accounts,allowed_chat_refs FROM viewer_accounts ORDER BY username"
                )
            ]
        )
        if sa.inspect(conn).has_table("_messages_media_backup"):
            result.append(query("SELECT * FROM _messages_media_backup ORDER BY id").all())
    engine.dispose()
    return result
