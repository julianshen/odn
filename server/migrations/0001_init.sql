-- Task 2 — spec §4.1 server-side schema (table/column names verbatim).
--
-- The §4.1 invariant: every message destined for a device gets a `deliveries`
-- row with a strictly increasing per-device `seq` assigned at persist time,
-- in the same transaction, before any push is attempted. The unique index
-- `deliveries_device_seq` makes a duplicate (device, seq) impossible at the
-- database level; `seq` values themselves are allocated by the store layer
-- (server/src/store/mod.rs) as MAX(seq)+1 per recipient device, inside the
-- same transaction as the message insert.

CREATE TABLE users (user_id TEXT PRIMARY KEY, handle TEXT UNIQUE NOT NULL, created_at TEXT NOT NULL);

CREATE TABLE devices (device_id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(user_id),
  apns_token TEXT, token_state TEXT NOT NULL CHECK(token_state IN ('active','stale','revoked')),
  env TEXT NOT NULL CHECK(env IN ('sandbox','production')),
  last_registered_at TEXT NOT NULL, last_seen_seq INTEGER NOT NULL DEFAULT 0);

CREATE TABLE conversations (conversation_id TEXT PRIMARY KEY, created_at TEXT NOT NULL);

CREATE TABLE conversation_members (conversation_id TEXT NOT NULL REFERENCES conversations(conversation_id),
  user_id TEXT NOT NULL REFERENCES users(user_id), PRIMARY KEY (conversation_id, user_id));

CREATE TABLE messages (message_id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL REFERENCES conversations(conversation_id),
  sender_user_id TEXT NOT NULL REFERENCES users(user_id), body TEXT NOT NULL,
  sent_at TEXT NOT NULL, received_at TEXT NOT NULL);

CREATE TABLE deliveries (message_id TEXT NOT NULL REFERENCES messages(message_id),
  recipient_device_id TEXT NOT NULL REFERENCES devices(device_id),
  seq INTEGER NOT NULL, apns_status TEXT, delivered_at TEXT, read_at TEXT,
  PRIMARY KEY (message_id, recipient_device_id));

CREATE UNIQUE INDEX deliveries_device_seq ON deliveries(recipient_device_id, seq);
