PRAGMA user_version = 1;

CREATE TABLE session (
    workspace TEXT NOT NULL,
    human TEXT NOT NULL,
    created INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE agents (
    profile TEXT NOT NULL CHECK (json_valid(profile)),
    name TEXT GENERATED ALWAYS AS (profile ->> 'name') STORED NOT NULL UNIQUE,
    attached INTEGER NOT NULL DEFAULT 1,
    native_id TEXT,
    introduced INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE members (
    channel TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY (channel, name)
) STRICT;

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    chat TEXT NOT NULL,
    sender TEXT NOT NULL,
    body TEXT NOT NULL,
    sent_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE INDEX history ON messages (chat, id);

CREATE TABLE images (
    message INTEGER NOT NULL REFERENCES messages(id),
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    data BLOB NOT NULL
) STRICT;
CREATE INDEX by_message ON images (message);

CREATE TABLE deliveries (
    message INTEGER NOT NULL REFERENCES messages(id),
    recipient TEXT NOT NULL REFERENCES agents(name),
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'running', 'done', 'uncertain', 'cancelled')),
    PRIMARY KEY (recipient, message)
) STRICT;
CREATE INDEX outstanding ON deliveries (recipient, state, message) WHERE state != 'done';

CREATE TABLE activity (
    id INTEGER PRIMARY KEY,
    agent TEXT NOT NULL REFERENCES agents(name),
    label TEXT NOT NULL,
    body TEXT NOT NULL,
    created INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE INDEX by_agent ON activity (agent, id);
