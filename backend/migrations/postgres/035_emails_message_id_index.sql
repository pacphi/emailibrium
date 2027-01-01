-- Migration 035: identical to the sqlite migration of the same number — see
-- that file for the full rationale.
CREATE INDEX IF NOT EXISTS idx_emails_account_message_id ON emails(account_id, message_id);
