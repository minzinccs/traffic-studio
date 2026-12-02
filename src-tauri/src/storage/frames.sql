-- Streaming frames are stored as flow entities whose payload links back to the
-- parent flow. The flow index excludes them, so a partial expression index keeps
-- `flow_frames` cheap without touching the request table scan.
CREATE INDEX IF NOT EXISTS flow_frames_by_parent
  ON entities(workspace_id, json_extract(payload,'$.flowId'))
  WHERE kind='flow' AND json_extract(payload,'$.type')='frame';
PRAGMA user_version = 9;
