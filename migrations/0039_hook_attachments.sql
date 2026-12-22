-- A Route rename must keep hook attachments (ON UPDATE CASCADE), and one
-- hook has at most one attachment per target. Ids and data stay; of the
-- duplicates, the lowest id stays. Nothing references this table.
CREATE TABLE hook_attachments_new (
 id INTEGER PRIMARY KEY,
 hook_id INTEGER NOT NULL REFERENCES hooks(id) ON DELETE CASCADE,
 route TEXT REFERENCES routes(name) ON DELETE CASCADE ON UPDATE CASCADE,
 team_id INTEGER REFERENCES teams(id) ON DELETE CASCADE,
 key_id INTEGER REFERENCES virtual_keys(id) ON DELETE CASCADE,
 global INTEGER NOT NULL DEFAULT 0,
 CHECK((route IS NOT NULL)+(team_id IS NOT NULL)+(key_id IS NOT NULL)+global=1)
);
INSERT INTO hook_attachments_new(id,hook_id,route,team_id,key_id,global)
 SELECT id,hook_id,route,team_id,key_id,global FROM hook_attachments
 WHERE id IN (SELECT min(id) FROM hook_attachments GROUP BY hook_id,route,team_id,key_id,global);
DROP TABLE hook_attachments;
ALTER TABLE hook_attachments_new RENAME TO hook_attachments;
CREATE INDEX hook_attachments_hook ON hook_attachments(hook_id);
CREATE UNIQUE INDEX hook_attachments_one_route ON hook_attachments(hook_id,route) WHERE route IS NOT NULL;
CREATE UNIQUE INDEX hook_attachments_one_team ON hook_attachments(hook_id,team_id) WHERE team_id IS NOT NULL;
CREATE UNIQUE INDEX hook_attachments_one_key ON hook_attachments(hook_id,key_id) WHERE key_id IS NOT NULL;
CREATE UNIQUE INDEX hook_attachments_one_global ON hook_attachments(hook_id) WHERE global=1;
