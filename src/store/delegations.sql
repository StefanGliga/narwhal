CREATE TABLE delegations (
    agent TEXT PRIMARY KEY REFERENCES agents(name),
    parent TEXT NOT NULL REFERENCES agents(name) CHECK (parent != agent),
    template TEXT NOT NULL,
    task INTEGER NOT NULL UNIQUE REFERENCES messages(id)
) STRICT;

ALTER TABLE messages ADD COLUMN report_for INTEGER REFERENCES delegations(task);
ALTER TABLE messages ADD COLUMN failure INTEGER NOT NULL DEFAULT 0
    CHECK (failure = 0 OR (failure = 1 AND report_for IS NOT NULL));

PRAGMA user_version = 3;
