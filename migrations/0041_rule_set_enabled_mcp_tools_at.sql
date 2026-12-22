-- A rule set can be turned off without deleting it or its attachments.
ALTER TABLE guardrail_sets ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;
-- When the cached MCP tool list was fetched (Unix seconds).
ALTER TABLE mcp_servers ADD COLUMN tools_at INTEGER;
