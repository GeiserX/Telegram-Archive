INSERT INTO accounts VALUES(1,'existing',103);
INSERT INTO users(id,first_name) VALUES(11,'target');
INSERT INTO chats(account_id,id,ref,type) VALUES(1,-7,'ref-target','group');
INSERT INTO messages(account_id,chat_id,id,date,text) VALUES(1,-7,1,'2026-01-01','keep');
INSERT INTO message_versions VALUES(1,1,1,-7,'original');
INSERT INTO media_transcripts VALUES(42,1,'existing',NULL,NULL,NULL);
INSERT INTO metadata VALUES('followed_migrations','[9]'),('owner_id','keep'),('backup_in_progress','0');
