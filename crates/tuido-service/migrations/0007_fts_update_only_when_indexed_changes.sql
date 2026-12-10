-- 0007: the FTS update trigger of 0002 fires for every UPDATE that names an
-- indexed column in SET, and `update_todo` always names all of them, so each
-- status change deleted and re-inserted the row's index entry. Reindex only
-- when an indexed value really changes.
DROP TRIGGER todos_fts_update;
CREATE TRIGGER todos_fts_update AFTER UPDATE OF title, note, description, url ON todos
WHEN old.title IS NOT new.title
  OR old.note IS NOT new.note
  OR old.description IS NOT new.description
  OR old.url IS NOT new.url
BEGIN
  DELETE FROM todos_fts WHERE id = old.id;
  INSERT INTO todos_fts (id, title, note, description, url)
  VALUES (new.id, new.title, new.note, new.description, new.url);
END;
