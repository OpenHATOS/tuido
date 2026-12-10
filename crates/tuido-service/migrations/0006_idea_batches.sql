-- 0006: idea batches. A batch snapshots a list's notes draft, hands it to a
-- brainstorming helper agent, and archives it when the helper finishes.
-- `todo_id` in idea_batch_todos is deliberately not a foreign key so a
-- batch's history survives deleting the todo.
CREATE TABLE idea_batches (
  id TEXT PRIMARY KEY,
  list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
  body TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('brainstorming','archived','abandoned')),
  helper_agent_id TEXT,
  helper_terminal TEXT,
  helper_where TEXT,
  summary TEXT,
  started_by TEXT NOT NULL,
  started_at TEXT NOT NULL,
  finished_at TEXT
);
CREATE UNIQUE INDEX idea_batches_one_active ON idea_batches(list_id) WHERE status = 'brainstorming';
CREATE INDEX idea_batches_by_list ON idea_batches(list_id, started_at);
CREATE TABLE idea_batch_todos (
  batch_id TEXT NOT NULL REFERENCES idea_batches(id) ON DELETE CASCADE,
  todo_id TEXT NOT NULL,
  change TEXT NOT NULL CHECK (change IN ('added','updated')),
  PRIMARY KEY (batch_id, todo_id)
);
