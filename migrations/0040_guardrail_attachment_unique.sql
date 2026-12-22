-- One rule set has at most one attachment per target. Of the duplicates,
-- the lowest id stays.
DELETE FROM guardrail_attachments WHERE id NOT IN (SELECT min(id) FROM guardrail_attachments GROUP BY set_id,route,team_id,key_id);
CREATE UNIQUE INDEX guardrail_attachments_one_route ON guardrail_attachments(set_id,route) WHERE route IS NOT NULL;
CREATE UNIQUE INDEX guardrail_attachments_one_team ON guardrail_attachments(set_id,team_id) WHERE team_id IS NOT NULL;
CREATE UNIQUE INDEX guardrail_attachments_one_key ON guardrail_attachments(set_id,key_id) WHERE key_id IS NOT NULL;
