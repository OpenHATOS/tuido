-- 0002: tracker url, description, blocked-by links, full-text search.
-- `blocked` is no longer stored; it is derived from open links.

ALTER TABLE todos ADD COLUMN url TEXT;
ALTER TABLE todos ADD COLUMN description TEXT;
UPDATE todos SET status = 'pending' WHERE status = 'blocked';

CREATE TABLE todo_links (
  blocked_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  blocker_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  created_by TEXT NOT NULL,
  PRIMARY KEY (blocked_id, blocker_id)
);
CREATE INDEX todo_links_blocker ON todo_links(blocker_id);

-- Self-contained (not external-content): `todos` has a TEXT primary key, so
-- its implicit rowid can change on VACUUM and would desync an external index.
CREATE VIRTUAL TABLE todos_fts USING fts5(
  id UNINDEXED, title, note, description, url,
  tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER todos_fts_insert AFTER INSERT ON todos BEGIN
  INSERT INTO todos_fts (id, title, note, description, url)
  VALUES (new.id, new.title, new.note, new.description, new.url);
END;
CREATE TRIGGER todos_fts_delete AFTER DELETE ON todos BEGIN
  DELETE FROM todos_fts WHERE id = old.id;
END;
CREATE TRIGGER todos_fts_update AFTER UPDATE OF title, note, description, url ON todos BEGIN
  DELETE FROM todos_fts WHERE id = old.id;
  INSERT INTO todos_fts (id, title, note, description, url)
  VALUES (new.id, new.title, new.note, new.description, new.url);
END;
INSERT INTO todos_fts (id, title, note, description, url)
  SELECT id, title, note, description, url FROM todos;
