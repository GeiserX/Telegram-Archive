-- Rows named gone-* are the duplicates that 9.16.0 removes for account 1. Rows named keep-* stay.
UPDATE accounts SET telegram_user_id=21 WHERE id=1;
INSERT INTO accounts(id,telegram_user_id) VALUES(2,22);
INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
  (1,7,'a','private',0),(1,8,'b','private',0),(2,7,'c','private',0);
INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
  (1,7,1,CURRENT_TIMESTAMP,0,0),(1,7,2,CURRENT_TIMESTAMP,0,0),(1,7,3,CURRENT_TIMESTAMP,0,0),
  (1,7,4,CURRENT_TIMESTAMP,0,0),(1,7,5,CURRENT_TIMESTAMP,0,0),(1,7,6,CURRENT_TIMESTAMP,0,0),
  (1,7,7,CURRENT_TIMESTAMP,0,0),(1,7,8,CURRENT_TIMESTAMP,0,0),(1,7,9,CURRENT_TIMESTAMP,0,0),
  (1,7,10,CURRENT_TIMESTAMP,0,0),(1,7,11,CURRENT_TIMESTAMP,0,0),(1,7,12,CURRENT_TIMESTAMP,0,0),
  (1,8,4,CURRENT_TIMESTAMP,0,0),(2,7,1,CURRENT_TIMESTAMP,0,0),(2,7,5,CURRENT_TIMESTAMP,0,0);
INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,downloaded) VALUES
  -- the pair
  (1,7,1,'gone-pair','audio','7/a.ogg',1),(1,7,1,'keep-pair','voice','7/a.ogg',1),
  -- two duplicates of one voice note
  (1,7,2,'gone-first','audio','7/b.ogg',1),(1,7,2,'gone-second','audio','7/b.ogg',1),
  (1,7,2,'keep-both','voice','7/b.ogg',1),
  -- another file, also when only the case differs
  (1,7,3,'keep-other-file','audio','7/c.mp3',1),(1,7,3,'keep-other-voice','voice','7/c.ogg',1),
  (1,7,3,'keep-other-case','audio','7/C.ogg',1),
  -- the voice row is in another chat, account or message
  (1,7,4,'keep-chat','audio','7/d.ogg',1),(1,8,4,'keep-chat-voice','voice','7/d.ogg',1),
  (1,7,5,'keep-account','audio','7/e.ogg',1),(2,7,5,'keep-account-voice','voice','7/e.ogg',1),
  (1,7,6,'keep-message','audio','7/f.ogg',1),(1,7,7,'keep-message-voice','voice','7/f.ogg',1),
  -- only one of the two
  (1,7,8,'keep-only-audio','audio','7/g.ogg',1),(1,7,9,'keep-only-voice','voice','7/h.ogg',1),
  -- one of the two is not downloaded
  (1,7,10,'keep-voice-missing','audio','7/i.ogg',1),(1,7,10,'keep-voice-pending','voice','7/i.ogg',0),
  (1,7,11,'keep-audio-pending','audio','7/j.ogg',0),(1,7,11,'keep-audio-voice','voice','7/j.ogg',1),
  -- no path, and a type that is not audio
  (1,7,12,'keep-no-path','audio',NULL,1),(1,7,12,'keep-no-path-voice','voice',NULL,1),
  (1,7,12,'keep-document','document','7/k.ogg',1),(1,7,12,'keep-document-voice','voice','7/k.ogg',1),
  -- a pair of the other account, removed in its own backup only
  (2,7,1,'keep-second-account','audio','7/a.ogg',1),(2,7,1,'keep-second-voice','voice','7/a.ogg',1);
INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at) VALUES(1,'gone-pair','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
