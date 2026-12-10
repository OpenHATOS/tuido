-- 0004: agent registry, todo claims and nudges (plan D).
-- `project`/`branch` are stored on the agent so one on a never-written list
-- still has a key; `list_id` is filled once the list exists.
CREATE TABLE agents (
  id TEXT PRIMARY KEY,
  actor TEXT NOT NULL,
  list_id TEXT REFERENCES lists(id) ON DELETE SET NULL,
  project TEXT NOT NULL,
  branch TEXT,
  pid INTEGER NOT NULL,
  host_pid INTEGER NOT NULL,
  host_start TEXT,
  hc_terminal TEXT,
  hc_space TEXT,
  hc_tab TEXT,
  hc_where TEXT,
  hc_state TEXT,
  idle_since TEXT,
  idea_batch TEXT,
  registered_at TEXT NOT NULL,
  last_seen TEXT NOT NULL,
  gone_at TEXT
);
CREATE INDEX agents_key ON agents(project, branch);

CREATE TABLE claims (
  todo_id TEXT PRIMARY KEY REFERENCES todos(id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents(id),
  claimed_at TEXT NOT NULL
);
CREATE INDEX claims_agent ON claims(agent_id);

-- Exactly one of agent_id (agent-level) or project (list-level) is set.
CREATE TABLE nudges (
  id TEXT PRIMARY KEY,
  agent_id TEXT REFERENCES agents(id),
  project TEXT,
  branch TEXT,
  text TEXT NOT NULL,
  created_at TEXT NOT NULL,
  delivered_at TEXT,
  delivered_to TEXT,
  CHECK ((agent_id IS NOT NULL) <> (project IS NOT NULL))
);
