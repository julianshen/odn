-- Task 3 — persisted bearer tokens for the dev-auth extension.
--
-- NOT part of the spec §4.1 schema: this backs the DEV-ONLY
-- `POST /v1/dev/token` bootstrap (see server/src/api/auth.rs), which exists
-- so the personal build can authenticate without a real identity provider.
-- Flagged for removal before release (TASKS.md Risks table).

CREATE TABLE auth_tokens (token TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(user_id), created_at TEXT NOT NULL);
