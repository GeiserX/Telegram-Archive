CREATE VIRTUAL TABLE IF NOT EXISTS media_transcripts_fts USING fts5(text, content='media_transcripts', content_rowid='id', tokenize='unicode61 remove_diacritics 2');

CREATE TRIGGER IF NOT EXISTS media_transcripts_fts_ai AFTER INSERT ON media_transcripts BEGIN
  INSERT INTO media_transcripts_fts(rowid, text) VALUES (new.id, new.text);
END;

CREATE TRIGGER IF NOT EXISTS media_transcripts_fts_ad AFTER DELETE ON media_transcripts BEGIN
  INSERT INTO media_transcripts_fts(media_transcripts_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE TRIGGER IF NOT EXISTS media_transcripts_fts_au AFTER UPDATE OF text ON media_transcripts BEGIN
  INSERT INTO media_transcripts_fts(media_transcripts_fts, rowid, text) VALUES ('delete', old.id, old.text);
  INSERT INTO media_transcripts_fts(rowid, text) VALUES (new.id, new.text);
END;
