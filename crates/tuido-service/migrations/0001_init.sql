-- tuido schema v1.
-- lists.branch is NULL for `path:` lists (outside git). SQLite treats NULLs as
-- distinct in UNIQUE constraints, so the store looks lists up with
-- `branch IS ?` rather than relying on the constraint for those.
CREATE TABLE lists (
  id TEXT PRIMARY KEY,
  project TEXT NOT NULL,
  branch TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (project, branch)
);

CREATE TABLE todos (
  id TEXT PRIMARY KEY,
  list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
  parent_id TEXT REFERENCES todos(id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  note TEXT,
  status TEXT NOT NULL CHECK (status IN ('pending', 'in_progress', 'done', 'blocked')),
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  created_by TEXT NOT NULL,
  updated_by TEXT NOT NULL
);
CREATE INDEX todos_tree ON todos (list_id, parent_id, position);

CREATE TABLE activity (
  id TEXT PRIMARY KEY,
  list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
  todo_id TEXT,
  actor TEXT NOT NULL,
  action TEXT NOT NULL,
  summary TEXT NOT NULL,
  at TEXT NOT NULL
);
CREATE INDEX activity_by_list ON activity (list_id, at);
