ALTER TABLE outbox ADD COLUMN target_kind TEXT NOT NULL DEFAULT '';
ALTER TABLE outbox ADD COLUMN target_id TEXT NOT NULL DEFAULT '';
UPDATE outbox SET target_kind = 'plan_nodes', target_id = substr(intent_key, 8, instr(substr(intent_key, 8), ':') - 1)
  WHERE kind = 'plan_verify_lane' AND intent_key LIKE 'verify:%:%';
UPDATE outbox SET target_kind = 'plan_nodes', target_id = (SELECT target_id FROM effect_ledger WHERE effect_key = outbox.intent_key)
  WHERE kind = 'effect' AND EXISTS (SELECT 1 FROM effect_ledger WHERE effect_key = outbox.intent_key);
CREATE INDEX outbox_target ON outbox (target_kind, target_id, state);
ALTER TABLE event_log ADD COLUMN scope BLOB;
