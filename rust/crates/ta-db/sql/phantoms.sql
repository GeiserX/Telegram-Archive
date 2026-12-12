-- 019. Match the two historical serializations, including malformed JSON.
raw_data IS NOT NULL AND (
    raw_data LIKE '%"action_type": "photo!_changed"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"photo!_changed"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type": "photo!_removed"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"photo!_removed"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type": "title!_changed"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"title!_changed"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type": "user!_joined"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"user!_joined"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type": "user!_left"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"user!_left"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type": "user!_added"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"user!_added"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type": "user!_kicked"%' ESCAPE '!' OR
    raw_data LIKE '%"action_type":"user!_kicked"%' ESCAPE '!'
)
