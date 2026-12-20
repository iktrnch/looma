ALTER TABLE jobs RENAME TO issue_jobs;
ALTER TABLE leases RENAME TO active_issues;
ALTER TABLE active_issues DROP COLUMN heartbeat;
ALTER TABLE active_issues DROP COLUMN expires;
ALTER TABLE active_issues DROP COLUMN attempt;
