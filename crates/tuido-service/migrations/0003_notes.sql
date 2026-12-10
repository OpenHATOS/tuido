-- 0003: one free-form notes document per list (repo + branch).
-- It lives in its own table so it follows `move_list` (which only re-keys the
-- `lists` row) and goes away with the list.
CREATE TABLE notes (
  list_id TEXT PRIMARY KEY REFERENCES lists(id) ON DELETE CASCADE,
  body TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT NOT NULL
);
