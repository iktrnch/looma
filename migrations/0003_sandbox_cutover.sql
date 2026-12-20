-- Keep prior PR and issue identity and flag worktrees that require explicit migration.
-- Native Codex/Claude histories cannot be resumed inside the isolated guest.
UPDATE jobs
SET data = json_set(data, '$.legacy', json('true'), '$.session', json('null'),
    '$.completed', json('null'), '$.interrupted', json('false'))
WHERE json_extract(data, '$.work.sandbox') IS NULL;

-- Historical review rows remain available for audit. The job projection uses Codex evidence only.
UPDATE jobs SET data = json_set(data, '$.evidence', json('null'))
WHERE json_extract(data, '$.evidence.provider') IS NOT NULL
  AND json_extract(data, '$.evidence.provider') <> 'codex';

CREATE TABLE controller(id INTEGER PRIMARY KEY CHECK(id=1),deployment TEXT NOT NULL);
