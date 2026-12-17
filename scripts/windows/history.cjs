'use strict';
const { DatabaseSync } = require('node:sqlite');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { homedir } = require('node:os');

const source = process.env.T3_HISTORY_DIR || join(homedir(), '.t3', 'userdata');
const v2 = 'orchestration_v2_projection_';
const field = (column, key) => `CASE WHEN json_valid(${column}) THEN json_extract(${column}, '$.${key}') END`;
const threads = `WITH threads AS (
  SELECT thread_id id, project_id project, title, archived_at archived, updated_at updated,
    ${field('payload_json', 'lineage.parentThreadId')} parent,
    ${field('payload_json', 'lineage.relationshipToParent')} relation
  FROM ${v2}threads WHERE deleted_at IS NULL
  UNION ALL
  SELECT thread_id, project_id, title, archived_at, updated_at, NULL, NULL
  FROM projection_threads l WHERE deleted_at IS NULL
    AND NOT EXISTS (SELECT 1 FROM ${v2}threads t WHERE t.thread_id=l.thread_id)
) `;

function run(db, input) {
  const { op, project = '', status = '', id = '' } = input;
  const offset = Number.isSafeInteger(input.offset) ? Math.max(0, input.offset) : 0;
  if (op === 'workspace') return require('./workspace.cjs')(db, id, offset, source);
  if (op === 'projects') return db.prepare(threads + `
    SELECT p.project_id id, p.title title FROM projection_projects p WHERE p.deleted_at IS NULL
    UNION ALL
    SELECT DISTINCT t.project id, t.project title FROM threads t
    WHERE NOT EXISTS (SELECT 1 FROM projection_projects p WHERE p.project_id=t.project AND p.deleted_at IS NULL)
    ORDER BY title COLLATE NOCASE
  `).all();
  if (op === 'list') return db.prepare(threads + `
    SELECT id, title FROM threads t WHERE ($project='' OR t.project=$project)
      AND ($status='' OR ($status='archived' AND t.archived IS NOT NULL)
        OR ($status='active' AND t.archived IS NULL)
        OR ($status='root' AND t.archived IS NULL AND t.parent IS NULL AND coalesce(t.relation,'')!='subagent')
        OR ($status='delegated' AND t.relation='subagent'))
    ORDER BY updated DESC, id LIMIT 201 OFFSET $offset
  `).all({ $project: project, $status: status, $offset: offset });
  if (op === 'messages') return db.prepare(threads + `
    , page AS MATERIALIZED (
      SELECT m.message_id id, m.role, ${field('m.payload_json', 'text')} text, m.created_at created
      FROM ${v2}messages m WHERE m.thread_id=? AND m.role IN ('user','assistant') AND m.streaming=0
      UNION ALL
      SELECT l.message_id, l.role, l.text, l.created_at FROM projection_thread_messages l
      WHERE l.thread_id=? AND l.role IN ('user','assistant') AND l.is_streaming=0
        AND NOT EXISTS (SELECT 1 FROM ${v2}messages m WHERE m.message_id=l.message_id)
      ORDER BY created, id LIMIT 21 OFFSET ?
    ) SELECT role, text FROM page WHERE EXISTS (SELECT 1 FROM threads WHERE threads.id=?) ORDER BY created, id
  `).all(id, id, offset, id);
  throw new Error('Unknown bridge operation');
}

let db;
try {
  const input = process.argv[2] === '--stdin'
    ? JSON.parse(readFileSync(0, 'utf8'))
    : JSON.parse(Buffer.from(process.argv[2], 'base64').toString());
  db = new DatabaseSync(join(source, 'statev2.sqlite'), { readOnly: true, timeout: 5000 });
  db.exec('PRAGMA query_only=ON; BEGIN');
  process.stdout.write(JSON.stringify(run(db, input)));
} catch (error) {
  process.stderr.write('The local history bridge could not complete this query.\n');
  process.exitCode = 1;
} finally {
  db?.close();
}
