'use strict';

const { DatabaseSync } = require('node:sqlite');
const { join } = require('node:path');
const { existsSync } = require('node:fs');

const PAGE = 50;
const LIMIT = 100;
const PLAN_NODE_LIMIT = 500;
const PLAN_EDGE_LIMIT = 2000;
const PLAN_META_LIMIT = 200;
const PLAN_BYTE_BUDGET = 3 * 1024 * 1024;
const prefix = 'orchestration_v2_projection_';
const thread = `
  SELECT t.thread_id id, t.title, t.archived_at, t.updated_at, t.provider_instance_id provider,
    json_extract(t.payload_json, '$.lineage.parentThreadId') parent_id,
    json_extract(t.payload_json, '$.lineage.rootThreadId') root_id,
    json_extract(t.payload_json, '$.modelSelection.model') model,
    json_extract(t.payload_json, '$.branch') branch,
    (SELECT status FROM ${prefix}runs r WHERE r.thread_id=t.thread_id ORDER BY ordinal DESC LIMIT 1) status
  FROM ${prefix}threads t WHERE t.deleted_at IS NULL
`;
const legacyThread = `
  SELECT t.thread_id id, t.title, t.archived_at, t.updated_at,
    json_extract(t.model_selection_json, '$.providerInstanceId') provider,
    json_extract(t.model_selection_json, '$.model') model, t.branch,
    (SELECT status FROM projection_thread_sessions s WHERE s.thread_id=t.thread_id) status
  FROM projection_threads t WHERE t.thread_id=? AND t.deleted_at IS NULL
    AND NOT EXISTS (SELECT 1 FROM ${prefix}threads v WHERE v.thread_id=t.thread_id)
`;
const clip = (value, width = 600) => String(value ?? '').slice(0, width);
const describe = (...parts) => parts.filter(Boolean).join(' · ');
const row = (title, detail, thread_id = null) => ({
  title: clip(title), detail: clip(detail, 1800), thread_id,
});
const section = (kind, title, rows) => ({ kind, title, rows });

function findThread(db, id) {
  return db.prepare(thread + ' AND t.thread_id=?').get(id)
    ?? db.prepare(legacyThread).get(id);
}

function decorate(data, parent) {
  return {
    id: data.id, title: clip(data.title, 300),
    status: data.archived_at ? 'Archived' : clip(data.status || '—', 80),
    parent_id: parent ?? data.parent_id ?? null,
  };
}

function hierarchy(db, fork, selected, offset) {
  const member = fork?.prepare(
    'SELECT root_thread_id, parent_thread_id FROM fork_orch_members WHERE thread_id=? AND deleted_at IS NULL',
  );
  const selectedMember = member?.get(selected.id);
  const ancestors = new Map();
  let item = selected;
  let relation = selectedMember;
  while (item && !ancestors.has(item.id) && ancestors.size < 32) {
    const entry = decorate(item, relation?.parent_thread_id);
    ancestors.set(item.id, entry);
    item = entry.parent_id ? findThread(db, entry.parent_id) : null;
    relation = item && member?.get(item.id);
  }
  const root = selectedMember?.root_thread_id ?? selected.root_id ?? [...ancestors.keys()].at(-1);
  const rootRow = findThread(db, root);
  const threads = new Map(rootRow ? [[root, decorate(rootRow)]] : []);
  for (const [id, entry] of [...ancestors].reverse()) threads.set(id, entry);
  const projected = db.prepare(thread + `
    AND (json_extract(t.payload_json, '$.lineage.rootThreadId')=?
      OR json_extract(t.payload_json, '$.lineage.parentThreadId')=?)
    ORDER BY t.created_at, t.thread_id LIMIT ? OFFSET ?
  `).all(root, root, PAGE + 1, offset);
  for (const entry of projected.slice(0, PAGE)) {
    threads.set(entry.id, decorate(entry, member?.get(entry.id)?.parent_thread_id));
  }
  const members = fork?.prepare(`
    SELECT thread_id, parent_thread_id FROM fork_orch_members
    WHERE root_thread_id=? AND deleted_at IS NULL
    ORDER BY depth, created_at, thread_id LIMIT ? OFFSET ?
  `).all(root, PAGE + 1, offset) ?? [];
  for (const entry of members.slice(0, PAGE)) {
    if (threads.has(entry.thread_id)) continue;
    const data = findThread(db, entry.thread_id);
    if (data) threads.set(data.id, decorate(data, entry.parent_thread_id));
  }
  return { root, threads: [...threads.values()], more: projected.length > PAGE || members.length > PAGE };
}

function planSections(db, fork, id, root) {
  const sections = [];
  const plans = fork?.prepare(`
    SELECT plan_id, title, state FROM fork_orch_plans WHERE root_thread_id=?
    ORDER BY state='active' DESC, updated_at DESC LIMIT 3
  `).all(root) ?? [];
  for (const plan of plans) {
    const nodes = fork.prepare(`
      SELECT node_id, title, kind, status, coalesce(thread_id,last_thread_id) thread_id
      FROM fork_orch_plan_nodes WHERE plan_id=? AND compacted_into IS NULL
      ORDER BY sort_key,node_id LIMIT ?
    `).all(plan.plan_id, LIMIT + 1);
    const edges = fork.prepare(`
      SELECT depends_on FROM fork_orch_plan_edges WHERE plan_id=? AND node_id=?
      ORDER BY depends_on LIMIT 13
    `);
    const rows = nodes.slice(0, LIMIT).map(node => {
      const deps = edges.all(plan.plan_id, node.node_id);
      const dependencies = deps.length ? 'Depends on ' + deps.slice(0, 12).map(dep => dep.depends_on).join(', ')
        + (deps.length > 12 ? ', …' : '') : '';
      return row(node.title, describe(node.node_id, node.kind, node.status, dependencies), node.thread_id);
    });
    if (nodes.length > LIMIT) rows.push(row('Additional plan nodes', 'Showing the first ' + LIMIT));
    sections.push(section('plan', describe(clip(plan.title), plan.state), rows));
  }
  const steps = db.prepare(`
    SELECT DISTINCT json_extract(j.value, '$.text') title, json_extract(j.value, '$.status') status
    FROM ${prefix}plans p, json_each(p.payload_json,'$.steps') j
    WHERE p.thread_id=? AND p.plan_id=(
      SELECT q.plan_id FROM ${prefix}plans q LEFT JOIN ${prefix}runs r ON r.run_id=q.run_id
      WHERE q.thread_id=? ORDER BY r.ordinal DESC, q.plan_id DESC LIMIT 1
    ) LIMIT ?
  `).all(id, id, LIMIT);
  if (steps.length) sections.push(section('plan', 'Thread plan', steps.map(s => row(s.title, s.status))));
  return sections;
}

function parseStringArray(raw, maxItems, maxChars) {
  try {
    const value = JSON.parse(raw);
    return Array.isArray(value) ? value.filter(item => typeof item === 'string')
      .slice(0, maxItems).map(item => clip(item, maxChars)) : [];
  } catch {
    return [];
  }
}

function planWorkspaceData(db, fork, id, root) {
  const plans = [];
  let bytes = 2;
  const itemBytes = value => Buffer.byteLength(JSON.stringify(value));
  const add = (items, value) => {
    const size = itemBytes(value) + (items.length ? 1 : 0);
    if (bytes + size > PLAN_BYTE_BUDGET - 1) return false;
    items.push(value);
    bytes += size;
    return true;
  };
  const markTruncated = plan => {
    if (plan.truncated_nodes) return;
    const before = itemBytes(plan);
    plan.truncated_nodes = true;
    bytes += itemBytes(plan) - before;
  };
  const rawPlans = fork?.prepare(`
    SELECT plan_id, title, state, revision, review_state, compacted_count FROM fork_orch_plans
    WHERE root_thread_id=? ORDER BY state='active' DESC, updated_at DESC LIMIT 5
  `).all(root) ?? [];
  for (const plan of rawPlans) {
    const rawNodes = fork.prepare(`
      SELECT node_id, title, kind, status, review_pending, sort_key, revision,
        coalesce(thread_id, last_thread_id) thread_id, done_via,
        coalesce(verified_head_sha, attested_sha, last_head) head_sha,
        owned_json, produces_json, consumes_json, spec, notes
      FROM fork_orch_plan_nodes WHERE plan_id=? AND compacted_into IS NULL
      ORDER BY sort_key, node_id LIMIT ?
    `).all(plan.plan_id, PLAN_NODE_LIMIT + 1);
    const result = { id: clip(plan.plan_id, 80), title: clip(plan.title, 200), state: clip(plan.state, 40),
      revision: Number(plan.revision || 1), review_state: clip(plan.review_state || '', 40),
      compacted_count: Number(plan.compacted_count || 0), truncated_nodes: rawNodes.length > PLAN_NODE_LIMIT,
      nodes: [], edges: [], findings: [], decisions: [] };
    if (!add(plans, result)) break;
    for (const node of rawNodes.slice(0, PLAN_NODE_LIMIT)) {
      const mapped = {
        id: clip(node.node_id, 80), title: clip(node.title, 200), kind: clip(node.kind || 'lane', 40),
        status: clip(node.status || 'pending', 40), review_pending: Boolean(node.review_pending),
        sort_key: Number(node.sort_key || 0), revision: Number(node.revision || 1),
        thread_id: node.thread_id ? clip(node.thread_id, 256) : null,
        done_via: node.done_via ? clip(node.done_via, 40) : null,
        head_sha: node.head_sha ? clip(node.head_sha, 12) : null,
        owned_files: parseStringArray(node.owned_json, 24, 160),
        produces: parseStringArray(node.produces_json, 16, 120),
        consumes: parseStringArray(node.consumes_json, 16, 120),
        spec: node.spec ? clip(node.spec, 1000) : null, notes: node.notes ? clip(node.notes, 1000) : null,
      };
      if (!add(result.nodes, mapped)) {
        markTruncated(result);
        break;
      }
    }
    const nodeIds = new Set(result.nodes.map(node => node.id));
    const rawEdges = fork.prepare(`
      SELECT depends_on prerequisite_id, node_id dependent_id FROM fork_orch_plan_edges
      WHERE plan_id=? ORDER BY depends_on, node_id LIMIT ?
    `).all(plan.plan_id, PLAN_EDGE_LIMIT);
    for (const edge of rawEdges) {
      if (nodeIds.has(edge.prerequisite_id) && nodeIds.has(edge.dependent_id)) add(result.edges, edge);
    }
    const rawFindings = fork.prepare(`
      SELECT finding_id id, severity, status, summary, node_id, source, note
      FROM fork_orch_plan_findings WHERE plan_id=?
      ORDER BY status='open' DESC, status='assigned' DESC, finding_id LIMIT ?
    `).all(plan.plan_id, PLAN_META_LIMIT);
    for (const item of rawFindings) {
      const mapped = { id: clip(item.id, 40), severity: clip(item.severity, 24), status: clip(item.status, 40),
        summary: clip(item.summary, 300), node_id: item.node_id ? clip(item.node_id, 80) : null,
        source: clip(item.source, 80), note: item.note ? clip(item.note, 1000) : null };
      if (mapped.node_id && !nodeIds.has(mapped.node_id)) continue;
      add(result.findings, mapped);
    }
    const rawDecisions = fork.prepare(`
      SELECT decision_id id, node_id, status, question, answer FROM fork_orch_plan_decisions
      WHERE plan_id=? ORDER BY status='pending' DESC, decision_id LIMIT ?
    `).all(plan.plan_id, PLAN_META_LIMIT);
    for (const item of rawDecisions) {
      const mapped = { id: clip(item.id, 40), node_id: clip(item.node_id, 80),
        status: clip(item.status, 40), question: clip(item.question, 800),
        answer: item.answer ? clip(item.answer, 1000) : null };
      if (!nodeIds.has(mapped.node_id)) continue;
      add(result.decisions, mapped);
    }
  }
  const steps = db.prepare(`
    SELECT json_extract(j.value, '$.text') title, json_extract(j.value, '$.status') status
    FROM ${prefix}plans p, json_each(p.payload_json,'$.steps') j
    WHERE p.thread_id=? AND p.plan_id=(
      SELECT q.plan_id FROM ${prefix}plans q LEFT JOIN ${prefix}runs r ON r.run_id=q.run_id
      WHERE q.thread_id=? ORDER BY r.ordinal DESC, q.plan_id DESC LIMIT 1
    ) LIMIT ?
  `).all(id, id, LIMIT);
  if (steps.length) {
    const result = { id: 'thread-steps', title: 'Thread plan', state: 'steps', revision: 1,
      review_state: 'steps', compacted_count: 0, truncated_nodes: false,
      nodes: [], edges: [], findings: [], decisions: [] };
    if (!add(plans, result)) return plans;
    for (const [i, step] of steps.entries()) {
      const node = { id: `step-${i}`, title: clip(step.title, 200), kind: 'step',
        status: ['completed', 'done'].includes(step.status) ? 'done'
          : ['in_progress', 'running'].includes(step.status) ? 'running' : 'pending',
        review_pending: false, sort_key: i, revision: 1, thread_id: null, done_via: null,
        head_sha: null, owned_files: [], produces: [], consumes: [], spec: null, notes: null };
      const existingNodes = result.nodes.length;
      if (!add(result.nodes, node)) { markTruncated(result); break; }
      if (result.nodes.length > 1) {
        const edge = { prerequisite_id: result.nodes.at(-2).id, dependent_id: node.id };
        if (!add(result.edges, edge)) {
          result.nodes.pop();
          bytes -= itemBytes(node) + (existingNodes ? 1 : 0);
          markTruncated(result);
          break;
        }
      }
    }
  }
  return plans;
}

function prSection(db, id) {
  const prs = db.prepare(`
    SELECT repository, number, url, source, json_extract(snapshot_json,'$.state') state
      FROM projection_thread_pull_requests WHERE thread_id=?
    UNION ALL
    SELECT json_extract(j.value,'$.repository'), json_extract(j.value,'$.number'),
      json_extract(j.value,'$.url'), json_extract(j.value,'$.source'),
      json_extract(j.value,'$.snapshot.state')
      FROM ${prefix}threads t, json_each(t.payload_json,'$.pullRequests') j
      WHERE t.thread_id=? LIMIT ?
  `).all(id, id, LIMIT);
  const seen = new Set();
  return section('prs', 'Linked pull requests', prs.filter(pr => {
    const key = pr.url ?? JSON.stringify([pr.repository, pr.number]);
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  }).map(pr => row(`${pr.repository} #${pr.number}`, describe(pr.state, pr.source, pr.url))));
}

function needsSection(db, fork, id, root) {
  const requests = db.prepare(`
    SELECT kind, status, created_at FROM ${prefix}runtime_requests WHERE thread_id=?
      AND resolved_at IS NULL ORDER BY created_at DESC LIMIT ?
  `).all(id, LIMIT).map(r => row(r.kind, describe(r.status, r.created_at)));
  const questions = fork?.prepare(`
    SELECT question, asker_thread_id FROM fork_orch_questions
      WHERE root_thread_id=? AND target_thread_id=? AND status='open'
      ORDER BY created_at DESC LIMIT ?
  `).all(root, id, LIMIT).map(q => row(q.question, 'Open question', q.asker_thread_id)) ?? [];
  const decisions = id === root ? fork?.prepare(`
    SELECT d.question, d.status FROM fork_orch_plan_decisions d JOIN fork_orch_plans p USING (plan_id)
      WHERE p.root_thread_id=? AND p.state='active' AND d.status='pending'
      ORDER BY d.created_at DESC LIMIT ?
  `).all(root, LIMIT).map(d => row(d.question, d.status)) ?? [] : [];
  return section('needs', 'Open requests', [...requests, ...questions, ...decisions]);
}

function detailsSections(fork, selected) {
  const details = [
    ['Thread ID', selected.id], ['Status', decorate(selected).status],
    ['Provider', selected.provider], ['Model', selected.model],
    ['Branch', selected.branch], ['Updated', selected.updated_at],
  ].filter(([, value]) => value).map(([title, detail]) => row(title, detail));
  const todos = fork?.prepare(`
    SELECT title,status,front_state FROM fork_orch_todos WHERE thread_id=?
    ORDER BY closed_at IS NOT NULL, sort_key, id LIMIT ?
  `).all(selected.id, LIMIT + 1) ?? [];
  const rows = todos.slice(0, LIMIT).map(todo => row(todo.title, describe(todo.status, todo.front_state)));
  if (todos.length > LIMIT) rows.push(row('Additional todos', 'Showing the first ' + LIMIT));
  return [section('details', 'Thread metadata', details), section('details', 'Todos', rows)];
}

module.exports = function workspace(db, id, offset, source) {
  const selected = findThread(db, id);
  if (!selected) throw new Error('Thread unavailable');
  const file = join(source, 'fork', 'orchestration.sqlite');
  const fork = existsSync(file) ? new DatabaseSync(file, { readOnly: true, timeout: 5000 }) : null;
  try {
    fork?.exec('PRAGMA query_only=ON; BEGIN');
    const { root, threads, more } = hierarchy(db, fork, selected, offset);
    const sections = offset === 0 ? [
      ...planSections(db, fork, id, root), prSection(db, id),
      needsSection(db, fork, id, root), ...detailsSections(fork, selected),
    ] : [];
    return { selected_id: id, threads, sections, more,
      plans: offset === 0 ? planWorkspaceData(db, fork, id, root) : [] };
  } finally {
    fork?.close();
  }
};
