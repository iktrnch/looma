DROP INDEX pending_deliveries;
ALTER TABLE deliveries ADD COLUMN is_new INTEGER NOT NULL DEFAULT 1;
ALTER TABLE deliveries ADD COLUMN issue_created TEXT NOT NULL DEFAULT '';

-- Batch ranks in 0010 cannot recover the priority of an uncheckpointed issue.
UPDATE deliveries SET priority=4294967295;
UPDATE deliveries
SET priority=coalesce(nullif(json_extract(c.data, '$.issue.priority'), 0), 4294967295),
    is_new=0,
    issue_created=coalesce(json_extract(c.data, '$.issue.created'), '')
FROM checkpoints AS c WHERE deliveries.issue=c.issue;

CREATE INDEX pending_deliveries ON deliveries(priority, is_new, issue_created, issue)
    WHERE status = 'Pending';
