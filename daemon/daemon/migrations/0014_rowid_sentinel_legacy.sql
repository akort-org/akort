-- F423: a legacy max(rowid) below -1 walks omitted-rowid inserts onto -1; storage.rs lifts it to 0 and new rows stay at or above -1.
CREATE TRIGGER thread_read_grants_rowid_not_below_sentinel
AFTER INSERT ON thread_read_grants WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'thread_read_grants rowids below -1 are reserved'); END;
CREATE TRIGGER account_sources_rowid_not_below_sentinel
AFTER INSERT ON account_sources WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'account_sources rowids below -1 are reserved'); END;
CREATE TRIGGER model_approval_policies_rowid_not_below_sentinel
AFTER INSERT ON model_approval_policies WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'model_approval_policies rowids below -1 are reserved'); END;
CREATE TRIGGER model_approval_bindings_rowid_not_below_sentinel
AFTER INSERT ON model_approval_bindings WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rowids below -1 are reserved'); END;
CREATE TRIGGER update_activations_rowid_not_below_sentinel
AFTER INSERT ON update_activations WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'update_activations rowids below -1 are reserved'); END;
CREATE TRIGGER update_resume_list_rowid_not_below_sentinel
AFTER INSERT ON update_resume_list WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'update_resume_list rowids below -1 are reserved'); END;
CREATE TRIGGER rotation_attempts_rowid_not_below_sentinel
AFTER INSERT ON rotation_attempts WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rowids below -1 are reserved'); END;
CREATE TRIGGER import_sessions_rowid_not_below_sentinel
AFTER INSERT ON import_sessions WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'import_sessions rowids below -1 are reserved'); END;
CREATE TRIGGER design_approvals_rowid_not_below_sentinel
AFTER INSERT ON design_approvals WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'design_approvals rowids below -1 are reserved'); END;
CREATE TRIGGER browser_tab_policies_rowid_not_below_sentinel
AFTER INSERT ON browser_tab_policies WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rowids below -1 are reserved'); END;
CREATE TRIGGER lane_completion_witnesses_rowid_not_below_sentinel
AFTER INSERT ON lane_completion_witnesses WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses rowids below -1 are reserved'); END;
