CREATE TABLE deliveries (
    issue TEXT PRIMARY KEY NOT NULL,
    id TEXT UNIQUE NOT NULL,
    wake_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'Pending'
        CHECK (status IN ('Pending', 'Running', 'Completed', 'Exhausted')),
    priority INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL CHECK (max_attempts > 0),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK (attempts BETWEEN 0 AND max_attempts)
);

CREATE INDEX pending_deliveries ON deliveries(priority DESC, created_at, id)
    WHERE status = 'Pending';
