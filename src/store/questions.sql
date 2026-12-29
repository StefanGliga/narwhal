-- Blocking questions are owned by a live MCP call. Only deferred batches
-- need to survive a runtime restart or a later Narwhal invocation.
CREATE TABLE pending_questions (
    message INTEGER PRIMARY KEY REFERENCES messages(id),
    batch TEXT NOT NULL CHECK (json_valid(batch))
) STRICT;

PRAGMA user_version = 2;
