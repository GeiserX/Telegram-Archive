UPDATE media SET type = 'sticker'
WHERE (type = 'video'
  AND file_name LIKE '%!_sticker.webm' ESCAPE '!'
  AND (mime_type = 'video/webm' OR mime_type IS NULL)
  AND COALESCE(width, 0) <= 512
  AND COALESCE(height, 0) <= 512
  AND COALESCE(duration, 0) <= 3)
   OR (type = 'document'
  AND file_name LIKE '%!_AnimatedSticker.tgs' ESCAPE '!');

UPDATE media_versions SET type = 'sticker'
WHERE (type = 'video'
  AND file_name LIKE '%!_sticker.webm' ESCAPE '!'
  AND (mime_type = 'video/webm' OR mime_type IS NULL)
  AND COALESCE(width, 0) <= 512
  AND COALESCE(height, 0) <= 512
  AND COALESCE(duration, 0) <= 3)
   OR (type = 'document'
  AND file_name LIKE '%!_AnimatedSticker.tgs' ESCAPE '!');
