-- Keep the cursor and policy together. Existing profiles and bindings are untouched.
CREATE TABLE tools_v19 (
  tool TEXT PRIMARY KEY NOT NULL CHECK(tool IN ('claude','codex','agy')),
  cursor INTEGER NOT NULL DEFAULT 0,
  routing_mode TEXT NOT NULL CHECK(routing_mode IN
    ('round_robin','most_remaining','least_remaining',
     'earliest_expiry_most_remaining','earliest_expiry_least_remaining','priority'))
);
INSERT INTO tools_v19 (tool,cursor,routing_mode)
  SELECT tool,cursor,(SELECT routing_mode FROM settings WHERE id=1) FROM tools;
DROP TABLE tools;
ALTER TABLE tools_v19 RENAME TO tools;

ALTER TABLE settings DROP COLUMN routing_mode;
ALTER TABLE settings ADD COLUMN hide_agy_claude_gpt_limits INTEGER NOT NULL DEFAULT 1
  CHECK(hide_agy_claude_gpt_limits IN (0,1));
PRAGMA user_version=19;
