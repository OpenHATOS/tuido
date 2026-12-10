-- Shared resources (plan E): global named semaphores with a FIFO queue.
CREATE TABLE resources (
    name        TEXT PRIMARY KEY,
    slots       INTEGER NOT NULL DEFAULT 1 CHECK (slots BETWEEN 1 AND 64),
    description TEXT,
    created_at  TEXT NOT NULL,
    created_by  TEXT NOT NULL
);

-- `holder` is an agent id or the literal `user`, so it is not a foreign key.
CREATE TABLE resource_holds (
    name        TEXT NOT NULL REFERENCES resources(name) ON DELETE CASCADE,
    holder      TEXT NOT NULL,
    purpose     TEXT,
    acquired_at TEXT NOT NULL,
    PRIMARY KEY (name, holder)
);

CREATE TABLE resource_queue (
    name        TEXT NOT NULL REFERENCES resources(name) ON DELETE CASCADE,
    holder      TEXT NOT NULL,
    purpose     TEXT,
    enqueued_at TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    PRIMARY KEY (name, holder)
);

CREATE TABLE resource_activity (
    id      TEXT PRIMARY KEY,
    name    TEXT NOT NULL,
    actor   TEXT NOT NULL,
    action  TEXT NOT NULL,
    summary TEXT NOT NULL,
    at      TEXT NOT NULL
);
CREATE INDEX resource_activity_at ON resource_activity(at DESC);
