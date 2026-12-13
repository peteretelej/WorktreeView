-- Enforce unique live agent token names while keeping existing secrets
-- working across upgrades. Pre-existing non-default 'agent' rows and
-- duplicate live names are renamed deterministically (bounded to 200 chars)
-- before creating the partial unique index.
UPDATE agent_tokens
SET name = substr(name, 1, 200 - length('-' || CAST(id AS TEXT))) || '-' || CAST(id AS TEXT)
WHERE revoked_at IS NULL AND is_default = 0 AND name = 'agent';

UPDATE agent_tokens
SET name = substr(name, 1, 200 - length('-' || CAST(id AS TEXT))) || '-' || CAST(id AS TEXT)
WHERE id IN (
  SELECT a.id
  FROM agent_tokens AS a
  WHERE a.revoked_at IS NULL
    AND EXISTS (
      SELECT 1
      FROM agent_tokens AS b
      WHERE b.revoked_at IS NULL
        AND b.name = a.name
        AND (
          b.is_default > a.is_default
          OR (b.is_default = a.is_default AND (b.created_at < a.created_at OR (b.created_at = a.created_at AND b.id < a.id)))
        )
    )
);

UPDATE agent_tokens
SET name = substr(name, 1, 200 - length('-' || CAST(id AS TEXT) || '-' || substr(secret_hash, 1, 8)))
           || '-' || CAST(id AS TEXT) || '-' || substr(secret_hash, 1, 8)
WHERE id IN (
  SELECT a.id
  FROM agent_tokens AS a
  WHERE a.revoked_at IS NULL
    AND EXISTS (
      SELECT 1
      FROM agent_tokens AS b
      WHERE b.revoked_at IS NULL
        AND b.name = a.name
        AND (
          b.is_default > a.is_default
          OR (b.is_default = a.is_default AND b.id < a.id)
        )
    )
);

CREATE UNIQUE INDEX agent_tokens_live_name
  ON agent_tokens(name)
  WHERE revoked_at IS NULL;
