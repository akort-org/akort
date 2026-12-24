-- S9 credential fences (Wave 3D-1 R5): immutable account class, upstream token revisions,
-- issuance history for dispatch registration, and the successor's activation record.

ALTER TABLE credential_accounts ADD COLUMN kind TEXT NOT NULL DEFAULT 'oauth_lease'
  CHECK (kind IN ('static', 'oauth_lease'));
-- Bumped whenever the owner's upstream access token changes; a 401 refreshes only at the current one.
ALTER TABLE credential_accounts ADD COLUMN token_revision INTEGER NOT NULL DEFAULT 0
  CHECK (token_revision >= 0);
-- Old owner: the successor acknowledged `ActivateCredentialOwner` for the stored proof.
ALTER TABLE credential_accounts ADD COLUMN activation_acked_at_ms INTEGER;
-- Successor: the transfer it activated, kept across re-auth so a redelivered proof is acked, not reapplied.
ALTER TABLE credential_accounts ADD COLUMN activated_transfer_id TEXT;

CREATE TRIGGER credential_accounts_kind_immutable
BEFORE UPDATE OF kind ON credential_accounts
WHEN OLD.kind IS NOT NEW.kind
BEGIN
  SELECT RAISE(ABORT, 'credential account kind is immutable');
END;

-- Every bearer the owner issued, live until it expires upstream even when revoked or superseded.
CREATE TABLE credential_issuances (
  account_key TEXT NOT NULL,
  peer_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  grant_generation INTEGER NOT NULL,
  token_generation INTEGER NOT NULL,
  token_revision INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL,
  revoked_at_ms INTEGER,
  superseded_at_ms INTEGER,
  PRIMARY KEY (account_key, peer_env_id, owner_epoch, grant_generation, token_generation)
);

CREATE INDEX credential_issuances_peer_expiry_idx ON credential_issuances (peer_env_id, expires_at_ms);
