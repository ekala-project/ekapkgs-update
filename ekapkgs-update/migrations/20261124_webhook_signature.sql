-- The X-Hub-Signature-256 of each webhook delivery. The delivery id is not
-- covered by the signature, so a captured body replayed under a new id is
-- recognised by its signature (the same body always has the same one).
ALTER TABLE webhook_deliveries ADD COLUMN signature TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_webhook_deliveries_signature
    ON webhook_deliveries(signature) WHERE signature IS NOT NULL;
