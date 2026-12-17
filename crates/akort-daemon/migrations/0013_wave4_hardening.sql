-- Wave 4 hardening; SQLite fires the newest trigger first, so new triggers stay off paths 0012 already reports.

-- F202/F172: rebuild guardrail_events with a non-null text key and the executed_model_mismatch kind.
CREATE TABLE guardrail_events_0013 (
  event_id TEXT NOT NULL PRIMARY KEY CONSTRAINT guardrail_events_event_id
    CHECK (typeof(event_id) = 'text' AND length(CAST(event_id AS BLOB)) >= 1),
  mission_id TEXT NOT NULL,
  kind TEXT NOT NULL CONSTRAINT guardrail_events_kind
    CHECK (kind IN ('file_lock_conflict_prevented','exclusive_resource_queued','stale_sha_blocked',
                    'untriaged_finding_blocked','executed_model_mismatch')),
  plan_node_id TEXT,
  detail TEXT,
  occurred_at TEXT NOT NULL
);
-- The fallback prefix is the shortest 'legacy-', 'legacy-0', ... no surviving text id extends, so a signed rowid never collides.
WITH RECURSIVE prefix(p) AS (
  SELECT 'legacy-'
  UNION ALL
  SELECT p || '0' FROM prefix
  WHERE EXISTS (SELECT 1 FROM guardrail_events WHERE typeof(event_id) = 'text' AND event_id GLOB (p || '*'))
)
INSERT INTO guardrail_events_0013 (event_id, mission_id, kind, plan_node_id, detail, occurred_at)
SELECT CASE WHEN typeof(event_id) = 'text' AND length(CAST(event_id AS BLOB)) >= 1 THEN event_id
            ELSE (SELECT p FROM prefix ORDER BY length(p) DESC LIMIT 1) || rowid END,
       mission_id, kind, plan_node_id, detail, occurred_at
FROM guardrail_events;
DROP TABLE guardrail_events;
ALTER TABLE guardrail_events_0013 RENAME TO guardrail_events;
CREATE INDEX guardrail_events_mission_idx ON guardrail_events (mission_id, kind);

-- F224: a `once` binding belongs to one requester; `mission`/`role` scope is chosen by the owner on approval.
ALTER TABLE model_approval_bindings ADD COLUMN requester_mission_id TEXT NOT NULL DEFAULT '';
ALTER TABLE model_approval_bindings ADD COLUMN requester_agent_id TEXT NOT NULL DEFAULT '';
ALTER TABLE model_approval_bindings ADD COLUMN scope TEXT NOT NULL DEFAULT 'once'
  CONSTRAINT model_approval_bindings_scope CHECK (scope IN ('once','mission','role'));
DROP INDEX model_approval_bindings_live_idx;
CREATE UNIQUE INDEX model_approval_bindings_live_idx
  ON model_approval_bindings (role, route_spec, selected_model, reasoning_effort, account_id,
                              account_generation, policy_revision, requester_mission_id, requester_agent_id)
  WHERE state IN ('pending','approved') AND scope = 'once';
DROP TRIGGER model_approval_bindings_never_replaced;
CREATE TRIGGER model_approval_bindings_never_replaced
BEFORE INSERT ON model_approval_bindings
WHEN EXISTS (SELECT 1 FROM model_approval_bindings WHERE approval_id = NEW.approval_id
             OR (NEW.scope = 'once' AND scope = 'once' AND state IN ('pending','approved')
                 AND role = NEW.role AND route_spec = NEW.route_spec
                 AND selected_model = NEW.selected_model AND reasoning_effort = NEW.reasoning_effort
                 AND account_id = NEW.account_id AND account_generation = NEW.account_generation
                 AND policy_revision = NEW.policy_revision
                 AND requester_mission_id = NEW.requester_mission_id
                 AND requester_agent_id = NEW.requester_agent_id))
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never replaced'); END;
CREATE TRIGGER model_approval_bindings_update_never_replaces
BEFORE UPDATE ON model_approval_bindings
WHEN NEW.scope = 'once' AND NEW.state IN ('pending','approved')
 AND EXISTS (SELECT 1 FROM model_approval_bindings WHERE approval_id <> OLD.approval_id
             AND scope = 'once' AND state IN ('pending','approved')
             AND role = NEW.role AND route_spec = NEW.route_spec
             AND selected_model = NEW.selected_model AND reasoning_effort = NEW.reasoning_effort
             AND account_id = NEW.account_id AND account_generation = NEW.account_generation
             AND policy_revision = NEW.policy_revision
             AND requester_mission_id = NEW.requester_mission_id
             AND requester_agent_id = NEW.requester_agent_id)
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never replaced'); END;
CREATE TRIGGER model_approval_bindings_requester_immutable
BEFORE UPDATE ON model_approval_bindings
WHEN NEW.requester_mission_id IS NOT OLD.requester_mission_id
  OR NEW.requester_agent_id IS NOT OLD.requester_agent_id
BEGIN SELECT RAISE(ABORT, 'an approval binding requester is immutable'); END;
CREATE TRIGGER model_approval_bindings_decision_final
BEFORE UPDATE ON model_approval_bindings
WHEN OLD.state <> 'pending'
 AND (NEW.decided_at_ms IS NOT OLD.decided_at_ms OR NEW.decided_by IS NOT OLD.decided_by
      OR NEW.scope IS NOT OLD.scope)
BEGIN SELECT RAISE(ABORT, 'an approval decision is final'); END;
CREATE TRIGGER model_approval_bindings_scope_on_approval
BEFORE UPDATE OF scope ON model_approval_bindings
WHEN NEW.scope IS NOT OLD.scope AND NOT (OLD.state = 'pending' AND NEW.state = 'approved')
BEGIN SELECT RAISE(ABORT, 'an approval binding scope changes only when it is approved'); END;
-- A state change out of denied/used is refused by model_approval_bindings_transition.
CREATE TRIGGER model_approval_bindings_terminal_final
BEFORE UPDATE ON model_approval_bindings
WHEN OLD.state IN ('denied','used') AND NEW.state IS OLD.state
BEGIN SELECT RAISE(ABORT, 'a denied or used approval binding is immutable'); END;
CREATE TRIGGER model_approval_bindings_never_deleted
BEFORE DELETE ON model_approval_bindings
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never deleted'); END;
CREATE TRIGGER model_approval_bindings_text_keys
BEFORE INSERT ON model_approval_bindings
WHEN (NEW.approval_id IS NOT NULL
      AND (typeof(NEW.approval_id) <> 'text' OR length(CAST(NEW.approval_id AS BLOB)) = 0))
  OR typeof(NEW.requester_mission_id) NOT IN ('text','null')
  OR typeof(NEW.requester_agent_id) NOT IN ('text','null')
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings keys are non-empty text'); END;
-- Only valid wider scopes are named, so an unknown scope still reports model_approval_bindings_scope.
CREATE TRIGGER model_approval_bindings_insert_once
BEFORE INSERT ON model_approval_bindings WHEN NEW.scope IN ('mission','role')
BEGIN SELECT RAISE(ABORT, 'an approval binding starts with once scope'); END;

-- F224: a reusable owner grant for one exact resolved tuple, per mission or per role.
CREATE TABLE model_approval_grants (
  grant_id TEXT NOT NULL PRIMARY KEY,
  source_approval_id TEXT REFERENCES model_approval_bindings (approval_id),
  scope TEXT NOT NULL CONSTRAINT model_approval_grants_scope CHECK (scope IN ('mission','role')),
  mission_id TEXT,
  role TEXT NOT NULL,
  route_spec TEXT NOT NULL,
  selected_model TEXT NOT NULL,
  reasoning_effort TEXT NOT NULL,
  account_id TEXT NOT NULL,
  account_generation INTEGER NOT NULL CHECK (typeof(account_generation) = 'integer' AND account_generation >= 1),
  policy_revision INTEGER NOT NULL CHECK (typeof(policy_revision) = 'integer' AND policy_revision >= 1),
  granted_by TEXT NOT NULL,
  granted_at_ms INTEGER NOT NULL,
  revoked_at_ms INTEGER,
  revoked_by TEXT,
  CONSTRAINT model_approval_grants_mission CHECK ((scope = 'mission') = (mission_id IS NOT NULL)),
  CONSTRAINT model_approval_grants_mission_id
    CHECK (mission_id IS NULL OR (typeof(mission_id) = 'text' AND length(CAST(mission_id AS BLOB)) >= 1)),
  CONSTRAINT model_approval_grants_revoker CHECK ((revoked_at_ms IS NULL) = (revoked_by IS NULL)),
  CONSTRAINT model_approval_grants_text
    CHECK (typeof(grant_id) = 'text' AND length(CAST(grant_id AS BLOB)) >= 1
           AND length(CAST(role AS BLOB)) >= 1 AND length(CAST(route_spec AS BLOB)) >= 1
           AND length(CAST(selected_model AS BLOB)) >= 1 AND length(CAST(reasoning_effort AS BLOB)) >= 1
           AND length(CAST(account_id AS BLOB)) >= 1 AND length(CAST(granted_by AS BLOB)) >= 1
           AND (revoked_by IS NULL OR length(CAST(revoked_by AS BLOB)) >= 1))
) WITHOUT ROWID;
CREATE UNIQUE INDEX model_approval_grants_active_mission_idx
  ON model_approval_grants (mission_id, role, route_spec, selected_model, reasoning_effort, account_id,
                            account_generation, policy_revision)
  WHERE revoked_at_ms IS NULL AND scope = 'mission';
CREATE UNIQUE INDEX model_approval_grants_active_role_idx
  ON model_approval_grants (role, route_spec, selected_model, reasoning_effort, account_id,
                            account_generation, policy_revision)
  WHERE revoked_at_ms IS NULL AND scope = 'role';
CREATE TRIGGER model_approval_grants_insert_active
BEFORE INSERT ON model_approval_grants WHEN NEW.revoked_at_ms IS NOT NULL OR NEW.revoked_by IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a model approval grant starts active'); END;
CREATE TRIGGER model_approval_grants_immutable
BEFORE UPDATE ON model_approval_grants
WHEN OLD.revoked_at_ms IS NOT NULL
  OR NEW.grant_id IS NOT OLD.grant_id OR NEW.source_approval_id IS NOT OLD.source_approval_id
  OR NEW.scope IS NOT OLD.scope OR NEW.mission_id IS NOT OLD.mission_id OR NEW.role IS NOT OLD.role
  OR NEW.route_spec IS NOT OLD.route_spec OR NEW.selected_model IS NOT OLD.selected_model
  OR NEW.reasoning_effort IS NOT OLD.reasoning_effort OR NEW.account_id IS NOT OLD.account_id
  OR NEW.account_generation IS NOT OLD.account_generation OR NEW.policy_revision IS NOT OLD.policy_revision
  OR NEW.granted_by IS NOT OLD.granted_by OR NEW.granted_at_ms IS NOT OLD.granted_at_ms
BEGIN SELECT RAISE(ABORT, 'a model approval grant is immutable once issued and revocation is final'); END;
CREATE TRIGGER model_approval_grants_never_replaced
BEFORE INSERT ON model_approval_grants
WHEN EXISTS (SELECT 1 FROM model_approval_grants WHERE grant_id = NEW.grant_id
             OR (revoked_at_ms IS NULL AND scope = NEW.scope AND mission_id IS NEW.mission_id
                 AND role = NEW.role AND route_spec = NEW.route_spec
                 AND selected_model = NEW.selected_model AND reasoning_effort = NEW.reasoning_effort
                 AND account_id = NEW.account_id AND account_generation = NEW.account_generation
                 AND policy_revision = NEW.policy_revision))
BEGIN SELECT RAISE(ABORT, 'model_approval_grants rows are never replaced'); END;
CREATE TRIGGER model_approval_grants_never_deleted
BEFORE DELETE ON model_approval_grants
BEGIN SELECT RAISE(ABORT, 'model_approval_grants rows are never deleted'); END;

-- F292: a local account pins its home's (st_dev, st_ino) and ancestor chain; a re-pin is a binding change.
ALTER TABLE account_sources ADD COLUMN home_dev INTEGER;
ALTER TABLE account_sources ADD COLUMN home_ino INTEGER;
ALTER TABLE account_sources ADD COLUMN home_chain_pins TEXT CONSTRAINT account_sources_home_chain_pins
  CHECK (home_chain_pins IS NULL OR (typeof(home_chain_pins) = 'text' AND json_valid(home_chain_pins)
    AND json_type(home_chain_pins) = 'array' AND length(CAST(home_chain_pins AS BLOB)) <= 4096));
-- A pin is all three columns or none, and its chain ends at the home's own [dev, ino]; account_sources_home_chain_pins reports non-array text.
CREATE TRIGGER account_sources_home_pin_shape_insert
BEFORE INSERT ON account_sources
WHEN (NEW.home_dev IS NULL) <> (NEW.home_ino IS NULL) OR (NEW.home_dev IS NULL) <> (NEW.home_chain_pins IS NULL)
  OR (NEW.home_dev IS NOT NULL AND NOT (
       NEW.source_kind IS 'local' AND typeof(NEW.home_dev) = 'integer' AND typeof(NEW.home_ino) = 'integer'
       AND (typeof(NEW.home_chain_pins) <> 'text' OR NOT json_valid(NEW.home_chain_pins)
            OR json_type(NEW.home_chain_pins) <> 'array' OR (json_array_length(NEW.home_chain_pins) >= 1
       AND NOT EXISTS (SELECT 1 FROM json_each(NEW.home_chain_pins)
                       WHERE type <> 'array' OR json_array_length(value) <> 2
                          OR json_type(value, '$[0]') <> 'integer' OR json_type(value, '$[1]') <> 'integer')
       AND json_extract(NEW.home_chain_pins, '$[#-1][0]') = NEW.home_dev
       AND json_extract(NEW.home_chain_pins, '$[#-1][1]') = NEW.home_ino))))
BEGIN SELECT RAISE(ABORT, 'a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account'); END;
CREATE TRIGGER account_sources_home_pin_shape_update
BEFORE UPDATE ON account_sources
WHEN (NEW.home_dev IS NULL) <> (NEW.home_ino IS NULL) OR (NEW.home_dev IS NULL) <> (NEW.home_chain_pins IS NULL)
  OR (NEW.home_dev IS NOT NULL AND NOT (
       NEW.source_kind IS 'local' AND typeof(NEW.home_dev) = 'integer' AND typeof(NEW.home_ino) = 'integer'
       AND (typeof(NEW.home_chain_pins) <> 'text' OR NOT json_valid(NEW.home_chain_pins)
            OR json_type(NEW.home_chain_pins) <> 'array' OR (json_array_length(NEW.home_chain_pins) >= 1
       AND NOT EXISTS (SELECT 1 FROM json_each(NEW.home_chain_pins)
                       WHERE type <> 'array' OR json_array_length(value) <> 2
                          OR json_type(value, '$[0]') <> 'integer' OR json_type(value, '$[1]') <> 'integer')
       AND json_extract(NEW.home_chain_pins, '$[#-1][0]') = NEW.home_dev
       AND json_extract(NEW.home_chain_pins, '$[#-1][1]') = NEW.home_ino))))
BEGIN SELECT RAISE(ABORT, 'a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account'); END;
CREATE TRIGGER account_sources_home_pin_kept
BEFORE UPDATE ON account_sources
WHEN NEW.source_kind = 'local'
 AND ((OLD.home_dev IS NOT NULL AND NEW.home_dev IS NULL)
      OR (OLD.home_chain_pins IS NOT NULL AND NEW.home_chain_pins IS NULL))
BEGIN SELECT RAISE(ABORT, 'a pinned local account home is never unpinned'); END;
-- The first pin records what the account already reaches, so only a change to an existing pin bumps.
CREATE TRIGGER account_sources_home_repin_bumps_generation
BEFORE UPDATE ON account_sources
WHEN NEW.generation <= OLD.generation
 AND ((OLD.home_dev IS NOT NULL AND (NEW.home_dev IS NOT OLD.home_dev OR NEW.home_ino IS NOT OLD.home_ino))
      OR (OLD.home_chain_pins IS NOT NULL AND NEW.home_chain_pins IS NOT OLD.home_chain_pins))
BEGIN SELECT RAISE(ABORT, 'an account binding change must bump its generation'); END;

-- F396: 0012 admitted nonzero ports with leading zeros, which revalidation now refuses; strip them as a binding change.
UPDATE account_sources
SET base_url = fix.url, generation = generation + 1
FROM (
  SELECT account_id, scheme || substr(auth, 1, sep - 1) || ':' || CAST(substr(auth, sep + 1) AS INTEGER) || path AS url,
         substr(auth, sep + 1) AS port
  FROM (
    SELECT account_id, scheme, auth, path,
      CASE WHEN substr(auth, 1, 1) = '['
           THEN (CASE WHEN substr(auth, instr(auth, ']') + 1, 1) = ':' THEN instr(auth, ']') + 1 ELSE 0 END)
           ELSE instr(auth, ':') END AS sep
    FROM (
      SELECT account_id, scheme, substr(rest, 1, cut - 1) AS auth, substr(rest, cut) AS path
      FROM (
        SELECT account_id, scheme, rest,
               CASE WHEN instr(rest, '/') > 0 THEN instr(rest, '/') ELSE length(rest) + 1 END AS cut
        FROM (
          SELECT account_id, CASE WHEN base_url GLOB 'https://*' THEN 'https://' ELSE 'http://' END AS scheme,
                 substr(base_url, CASE WHEN base_url GLOB 'https://*' THEN 9 ELSE 8 END) AS rest
          FROM account_sources
          WHERE base_url GLOB 'https://*' OR base_url GLOB 'http://*'
        )
      )
    )
  )
  WHERE sep > 0
) AS fix
WHERE account_sources.account_id = fix.account_id
  AND length(fix.port) BETWEEN 1 AND 5 AND fix.port NOT GLOB '*[^0-9]*' AND fix.port GLOB '0*'
  AND CAST(fix.port AS INTEGER) BETWEEN 1 AND 65535;

-- F255(3)/F399/F406: a plain DNS/IPv4 host (one absolute root dot allowed)[:port] or RFC 4291 [ipv6][:port] authority, port 1..=65535 without leading zeros.
CREATE VIEW account_sources_base_url_authority AS
SELECT account_id,
  clean
  AND CASE WHEN bracketed
        THEN host <> '' AND instr(host, ':') > 0 AND host NOT GLOB '*[^0-9A-Fa-f:]*' AND (after = '' OR after GLOB ':*')
             AND host <> ':' AND host NOT GLOB '*:::*' AND host NOT GLOB '*::*::*'
             AND host NOT GLOB ':[^:]*' AND host NOT GLOB '*[^:]:'
             AND host NOT GLOB '*[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]*'
             AND CASE WHEN host = '::' THEN 1
                      WHEN host GLOB '::*' OR host GLOB '*::' THEN colons - 1 <= 7
                      WHEN host GLOB '*::*' THEN colons <= 7
                      ELSE colons = 7 END
        ELSE dns <> '' AND length(dns) <= 253 AND dns NOT GLOB '*[^A-Za-z0-9.-]*'
             AND dns NOT GLOB '.*' AND dns NOT GLOB '*.' AND dns NOT GLOB '*..*'
             AND dns NOT GLOB '-*' AND dns NOT GLOB '*-' AND dns NOT GLOB '*.-*' AND dns NOT GLOB '*-.*'
             AND dns NOT GLOB ('*' || replace(hex(zeroblob(64)), '00', '[A-Za-z0-9-]') || '*') END
  AND (port IS NULL OR (length(port) BETWEEN 1 AND 5 AND port NOT GLOB '*[^0-9]*'
                        AND port NOT GLOB '0*' AND CAST(port AS INTEGER) <= 65535)) AS plain
FROM (
 SELECT *, length(host) - length(replace(host, ':', '')) AS colons,
   CASE WHEN host GLOB '*.' THEN substr(host, 1, length(host) - 1) ELSE host END AS dns
 FROM (
  SELECT account_id, clean, bracketed,
    CASE WHEN bracketed THEN substr(auth, 2, max(close - 2, 0))
         WHEN colon > 0 THEN substr(auth, 1, colon - 1) ELSE auth END AS host,
    CASE WHEN bracketed AND close > 0 THEN substr(auth, close + 1) ELSE '' END AS after,
    CASE WHEN bracketed THEN (CASE WHEN close > 0 AND substr(auth, close + 1, 1) = ':'
                                   THEN substr(auth, close + 2) END)
         WHEN colon > 0 THEN substr(auth, colon + 1) END AS port
  FROM (
    SELECT account_id, clean, auth, substr(auth, 1, 1) = '[' AS bracketed,
           instr(auth, ']') AS close, instr(auth, ':') AS colon
    FROM (
      SELECT account_id,
        instr(CAST(base_url AS BLOB), x'00') = 0
          AND base_url NOT GLOB ('*[' || char(1) || '-' || char(32) || char(127) || '-' || char(160)
                                 || char(5760) || char(8192) || '-' || char(8202) || char(8232) || char(8233)
                                 || char(8239) || char(8287) || char(12288) || ']*') AS clean,
        CASE WHEN instr(rest, '/') > 0 THEN substr(rest, 1, instr(rest, '/') - 1) ELSE rest END AS auth
      FROM (
        SELECT account_id, substr(base_url, CASE WHEN base_url GLOB 'https://*' THEN 9 ELSE 8 END) AS rest,
               base_url
        FROM account_sources
        WHERE base_url GLOB 'https://*' OR base_url GLOB 'http://*'
      )
    )
  )
 )
);
-- AFTER, so the account_sources_base_url CHECK reports scheme, userinfo, query and fragment first.
CREATE TRIGGER account_sources_base_url_plain_insert
AFTER INSERT ON account_sources WHEN NEW.base_url IS NOT NULL
BEGIN
  SELECT RAISE(ABORT, 'account_sources_base_url: the authority must be a plain host[:port] with no whitespace or control characters')
  FROM account_sources_base_url_authority WHERE account_id = NEW.account_id AND NOT plain;
END;
CREATE TRIGGER account_sources_base_url_plain_update
AFTER UPDATE OF base_url ON account_sources WHEN NEW.base_url IS NOT NULL
BEGIN
  SELECT RAISE(ABORT, 'account_sources_base_url: the authority must be a plain host[:port] with no whitespace or control characters')
  FROM account_sources_base_url_authority WHERE account_id = NEW.account_id AND NOT plain;
END;

-- F171: design gates, browser bindings and rotation attempts are append-only history.
CREATE TRIGGER design_approvals_pending_transition
BEFORE UPDATE OF gate_state ON design_approvals
WHEN OLD.gate_state = 'pending' AND NEW.gate_state NOT IN ('pending','approved','revise')
BEGIN SELECT RAISE(ABORT, 'a pending design moves to approved or revise only; a waiver is a new revision'); END;
CREATE TRIGGER design_approvals_never_deleted
BEFORE DELETE ON design_approvals
BEGIN SELECT RAISE(ABORT, 'design_approvals rows are never deleted'); END;
CREATE TRIGGER design_approvals_text_insert
BEFORE INSERT ON design_approvals
WHEN (NEW.plan_id IS NOT NULL AND (typeof(NEW.plan_id) <> 'text' OR length(CAST(NEW.plan_id AS BLOB)) = 0))
  OR (NEW.node_id IS NOT NULL AND (typeof(NEW.node_id) <> 'text' OR length(CAST(NEW.node_id AS BLOB)) = 0))
  OR (NEW.approver IS NOT NULL AND (typeof(NEW.approver) <> 'text' OR length(CAST(NEW.approver AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'design_approvals keys and approver are non-empty text'); END;
CREATE TRIGGER design_approvals_text_update
BEFORE UPDATE ON design_approvals
WHEN (NEW.plan_id IS NOT NULL AND (typeof(NEW.plan_id) <> 'text' OR length(CAST(NEW.plan_id AS BLOB)) = 0))
  OR (NEW.node_id IS NOT NULL AND (typeof(NEW.node_id) <> 'text' OR length(CAST(NEW.node_id AS BLOB)) = 0))
  OR (NEW.approver IS NOT NULL AND (typeof(NEW.approver) <> 'text' OR length(CAST(NEW.approver AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'design_approvals keys and approver are non-empty text'); END;

CREATE TRIGGER browser_tab_policies_never_deleted
BEFORE DELETE ON browser_tab_policies
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rows are never deleted'); END;
CREATE TRIGGER browser_tab_policies_text_keys
BEFORE INSERT ON browser_tab_policies
WHEN (NEW.binding_id IS NOT NULL AND (typeof(NEW.binding_id) <> 'text' OR length(CAST(NEW.binding_id AS BLOB)) = 0))
  OR (NEW.actor IS NOT NULL AND (typeof(NEW.actor) <> 'text' OR length(CAST(NEW.actor AS BLOB)) = 0))
  OR (NEW.mission_id IS NOT NULL AND (typeof(NEW.mission_id) <> 'text' OR length(CAST(NEW.mission_id AS BLOB)) = 0))
  OR (NEW.profile_id IS NOT NULL AND (typeof(NEW.profile_id) <> 'text' OR length(CAST(NEW.profile_id AS BLOB)) = 0))
  OR (NEW.tab_id IS NOT NULL AND (typeof(NEW.tab_id) <> 'text' OR length(CAST(NEW.tab_id AS BLOB)) = 0))
  OR (NEW.frame_id IS NOT NULL AND (typeof(NEW.frame_id) <> 'text' OR length(CAST(NEW.frame_id AS BLOB)) = 0))
  OR (NEW.document_id IS NOT NULL AND (typeof(NEW.document_id) <> 'text' OR length(CAST(NEW.document_id AS BLOB)) = 0))
  OR (NEW.origin IS NOT NULL AND (typeof(NEW.origin) <> 'text' OR length(CAST(NEW.origin AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies keys are non-empty text'); END;

CREATE TRIGGER rotation_attempts_never_deleted
BEFORE DELETE ON rotation_attempts
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rows are never deleted'); END;
CREATE TRIGGER rotation_attempts_text_keys
BEFORE INSERT ON rotation_attempts
WHEN (NEW.attempt_id IS NOT NULL AND (typeof(NEW.attempt_id) <> 'text' OR length(CAST(NEW.attempt_id AS BLOB)) = 0))
  OR (NEW.agent_id IS NOT NULL AND (typeof(NEW.agent_id) <> 'text' OR length(CAST(NEW.agent_id AS BLOB)) = 0))
  OR (NEW.provider IS NOT NULL AND (typeof(NEW.provider) <> 'text' OR length(CAST(NEW.provider AS BLOB)) = 0))
  OR (NEW.from_account_id IS NOT NULL
      AND (typeof(NEW.from_account_id) <> 'text' OR length(CAST(NEW.from_account_id AS BLOB)) = 0))
  OR (NEW.to_account_id IS NOT NULL
      AND (typeof(NEW.to_account_id) <> 'text' OR length(CAST(NEW.to_account_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'rotation_attempts keys are non-empty text'); END;
CREATE TRIGGER rotation_attempts_switch_target
BEFORE UPDATE ON rotation_attempts
WHEN (NEW.to_account_id IS NOT NULL
      AND (typeof(NEW.to_account_id) <> 'text' OR length(CAST(NEW.to_account_id AS BLOB)) = 0))
  OR (NEW.outcome = 'switched' AND NEW.to_account_id IS NULL)
BEGIN SELECT RAISE(ABORT, 'a switched rotation attempt names a non-empty target account'); END;

-- F172: text keys, and a test_ids BLOB never passes for JSON text.
CREATE TRIGGER lane_completion_witnesses_text_keys
BEFORE INSERT ON lane_completion_witnesses
WHEN (NEW.test_ids IS NOT NULL AND typeof(NEW.test_ids) <> 'text')
  OR (NEW.plan_id IS NOT NULL AND (typeof(NEW.plan_id) <> 'text' OR length(CAST(NEW.plan_id AS BLOB)) = 0))
  OR (NEW.node_id IS NOT NULL AND (typeof(NEW.node_id) <> 'text' OR length(CAST(NEW.node_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses keys and test_ids are non-empty text'); END;
CREATE TRIGGER thread_read_grants_text_keys
BEFORE INSERT ON thread_read_grants
WHEN NEW.grant_id IS NOT NULL AND (typeof(NEW.grant_id) <> 'text' OR length(CAST(NEW.grant_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'thread_read_grants keys are non-empty text'); END;
CREATE TRIGGER account_sources_text_keys
BEFORE INSERT ON account_sources
WHEN NEW.account_id IS NOT NULL AND (typeof(NEW.account_id) <> 'text' OR length(CAST(NEW.account_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'account_sources keys are non-empty text'); END;
CREATE TRIGGER model_approval_policies_text_keys
BEFORE INSERT ON model_approval_policies
WHEN (NEW.role IS NOT NULL AND (typeof(NEW.role) <> 'text' OR length(CAST(NEW.role AS BLOB)) = 0))
  OR (NEW.model IS NOT NULL AND (typeof(NEW.model) <> 'text' OR length(CAST(NEW.model AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'model_approval_policies keys are non-empty text'); END;
CREATE TRIGGER update_activations_text_keys
BEFORE INSERT ON update_activations
WHEN NEW.update_id IS NOT NULL AND (typeof(NEW.update_id) <> 'text' OR length(CAST(NEW.update_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'update_activations keys are non-empty text'); END;
CREATE TRIGGER update_resume_list_text_keys
BEFORE INSERT ON update_resume_list
WHEN (NEW.update_id IS NOT NULL AND (typeof(NEW.update_id) <> 'text' OR length(CAST(NEW.update_id AS BLOB)) = 0))
  OR (NEW.agent_id IS NOT NULL AND (typeof(NEW.agent_id) <> 'text' OR length(CAST(NEW.agent_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'update_resume_list keys are non-empty text'); END;
CREATE TRIGGER import_sessions_text_keys
BEFORE INSERT ON import_sessions
WHEN NEW.import_id IS NOT NULL AND (typeof(NEW.import_id) <> 'text' OR length(CAST(NEW.import_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'import_sessions keys are non-empty text'); END;

-- F397/F409: REPLACE deletes a rowid holder unseen; -1 is BEFORE INSERT's omitted-rowid sentinel, so it is refused AFTER.
CREATE TRIGGER thread_read_grants_rowid_never_replaced
BEFORE INSERT ON thread_read_grants WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM thread_read_grants WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'thread_read_grants rows are never replaced'); END;
CREATE TRIGGER thread_read_grants_rowid_not_sentinel
AFTER INSERT ON thread_read_grants WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'thread_read_grants rowid -1 is reserved'); END;
CREATE TRIGGER thread_read_grants_rowid_immutable
BEFORE UPDATE ON thread_read_grants WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'thread_read_grants rowid is immutable'); END;
CREATE TRIGGER account_sources_rowid_never_replaced
BEFORE INSERT ON account_sources WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM account_sources WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'account_sources rows are never replaced'); END;
CREATE TRIGGER account_sources_rowid_not_sentinel
AFTER INSERT ON account_sources WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'account_sources rowid -1 is reserved'); END;
CREATE TRIGGER account_sources_rowid_immutable
BEFORE UPDATE ON account_sources WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'account_sources rowid is immutable'); END;
CREATE TRIGGER model_approval_policies_rowid_never_replaced
BEFORE INSERT ON model_approval_policies WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM model_approval_policies WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'model_approval_policies rows are never replaced'); END;
CREATE TRIGGER model_approval_policies_rowid_not_sentinel
AFTER INSERT ON model_approval_policies WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'model_approval_policies rowid -1 is reserved'); END;
CREATE TRIGGER model_approval_policies_rowid_immutable
BEFORE UPDATE ON model_approval_policies WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'model_approval_policies rowid is immutable'); END;
CREATE TRIGGER model_approval_bindings_rowid_never_replaced
BEFORE INSERT ON model_approval_bindings WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM model_approval_bindings WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never replaced'); END;
CREATE TRIGGER model_approval_bindings_rowid_not_sentinel
AFTER INSERT ON model_approval_bindings WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rowid -1 is reserved'); END;
CREATE TRIGGER model_approval_bindings_rowid_immutable
BEFORE UPDATE ON model_approval_bindings WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rowid is immutable'); END;
CREATE TRIGGER update_activations_rowid_never_replaced
BEFORE INSERT ON update_activations WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM update_activations WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'update_activations rows are never replaced'); END;
CREATE TRIGGER update_activations_rowid_not_sentinel
AFTER INSERT ON update_activations WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'update_activations rowid -1 is reserved'); END;
CREATE TRIGGER update_activations_rowid_immutable
BEFORE UPDATE ON update_activations WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'update_activations rowid is immutable'); END;
CREATE TRIGGER update_resume_list_rowid_never_replaced
BEFORE INSERT ON update_resume_list WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM update_resume_list WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'update_resume_list rows are never replaced'); END;
CREATE TRIGGER update_resume_list_rowid_not_sentinel
AFTER INSERT ON update_resume_list WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'update_resume_list rowid -1 is reserved'); END;
CREATE TRIGGER update_resume_list_rowid_immutable
BEFORE UPDATE ON update_resume_list WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'update_resume_list rowid is immutable'); END;
CREATE TRIGGER rotation_attempts_rowid_never_replaced
BEFORE INSERT ON rotation_attempts WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM rotation_attempts WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rows are never replaced'); END;
CREATE TRIGGER rotation_attempts_rowid_not_sentinel
AFTER INSERT ON rotation_attempts WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rowid -1 is reserved'); END;
CREATE TRIGGER rotation_attempts_rowid_immutable
BEFORE UPDATE ON rotation_attempts WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rowid is immutable'); END;
CREATE TRIGGER import_sessions_rowid_never_replaced
BEFORE INSERT ON import_sessions WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM import_sessions WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'import_sessions rows are never replaced'); END;
CREATE TRIGGER import_sessions_rowid_not_sentinel
AFTER INSERT ON import_sessions WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'import_sessions rowid -1 is reserved'); END;
CREATE TRIGGER import_sessions_rowid_immutable
BEFORE UPDATE ON import_sessions WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'import_sessions rowid is immutable'); END;
CREATE TRIGGER design_approvals_rowid_never_replaced
BEFORE INSERT ON design_approvals WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM design_approvals WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'design_approvals rows are never replaced'); END;
CREATE TRIGGER design_approvals_rowid_not_sentinel
AFTER INSERT ON design_approvals WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'design_approvals rowid -1 is reserved'); END;
CREATE TRIGGER design_approvals_rowid_immutable
BEFORE UPDATE ON design_approvals WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'design_approvals rowid is immutable'); END;
CREATE TRIGGER browser_tab_policies_rowid_never_replaced
BEFORE INSERT ON browser_tab_policies WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM browser_tab_policies WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rows are never replaced'); END;
CREATE TRIGGER browser_tab_policies_rowid_not_sentinel
AFTER INSERT ON browser_tab_policies WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rowid -1 is reserved'); END;
CREATE TRIGGER browser_tab_policies_rowid_immutable
BEFORE UPDATE ON browser_tab_policies WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rowid is immutable'); END;
CREATE TRIGGER lane_completion_witnesses_rowid_never_replaced
BEFORE INSERT ON lane_completion_witnesses WHEN NEW._rowid_ <> -1 AND EXISTS (SELECT 1 FROM lane_completion_witnesses WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses rows are never replaced'); END;
CREATE TRIGGER lane_completion_witnesses_rowid_not_sentinel
AFTER INSERT ON lane_completion_witnesses WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses rowid -1 is reserved'); END;
CREATE TRIGGER lane_completion_witnesses_rowid_immutable
BEFORE UPDATE ON lane_completion_witnesses WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses rowid is immutable'); END;

-- F410: an epoch or revision compares as an integer, so a REAL or text value never passes for a bump.
CREATE TRIGGER account_sources_generation_integer_insert
BEFORE INSERT ON account_sources WHEN NEW.generation IS NOT NULL AND typeof(NEW.generation) <> 'integer'
BEGIN SELECT RAISE(ABORT, 'account_sources generation must be an integer'); END;
CREATE TRIGGER account_sources_generation_integer_update
BEFORE UPDATE OF generation ON account_sources WHEN NEW.generation IS NOT NULL AND typeof(NEW.generation) <> 'integer'
BEGIN SELECT RAISE(ABORT, 'account_sources generation must be an integer'); END;
CREATE TRIGGER model_approval_policies_revision_integer_insert
BEFORE INSERT ON model_approval_policies
WHEN NEW.policy_revision IS NOT NULL AND typeof(NEW.policy_revision) <> 'integer'
BEGIN SELECT RAISE(ABORT, 'model_approval_policies policy_revision must be an integer'); END;
CREATE TRIGGER model_approval_policies_revision_integer_update
BEFORE UPDATE OF policy_revision ON model_approval_policies
WHEN NEW.policy_revision IS NOT NULL AND typeof(NEW.policy_revision) <> 'integer'
BEGIN SELECT RAISE(ABORT, 'model_approval_policies policy_revision must be an integer'); END;
CREATE TRIGGER model_approval_bindings_epochs_integer
BEFORE INSERT ON model_approval_bindings
WHEN (NEW.account_generation IS NOT NULL AND typeof(NEW.account_generation) <> 'integer')
  OR (NEW.policy_revision IS NOT NULL AND typeof(NEW.policy_revision) <> 'integer')
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings epochs are integers'); END;
