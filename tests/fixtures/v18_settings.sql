-- Recreate the tables used by the pre-agent-routing migration fixtures.
ALTER TABLE tools DROP COLUMN routing_mode;
DROP TABLE settings;
CREATE TABLE settings(id INTEGER PRIMARY KEY CHECK(id=1), routing_mode TEXT NOT NULL);
INSERT INTO settings VALUES(1, 'round_robin');
