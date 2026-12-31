CREATE TABLE accounts (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  access_hash BLOB NOT NULL UNIQUE
);

CREATE TABLE web_sessions (
  token_hash BLOB PRIMARY KEY NOT NULL,
  owner INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
);

CREATE TABLE pairings (
  id TEXT PRIMARY KEY NOT NULL,
  label TEXT NOT NULL,
  code_hash BLOB NOT NULL UNIQUE,
  device_hash BLOB NOT NULL UNIQUE,
  expires_at INTEGER NOT NULL,
  owner INTEGER REFERENCES accounts(id) ON DELETE CASCADE,
  activated INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE instances (
  id TEXT PRIMARY KEY NOT NULL,
  label TEXT NOT NULL,
  owner INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  token_hash BLOB NOT NULL UNIQUE,
  revoked INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX instances_by_owner ON instances(owner);

PRAGMA user_version = 1;
