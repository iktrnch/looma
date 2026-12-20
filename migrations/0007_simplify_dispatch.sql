DROP TABLE active_issues;
ALTER TABLE control ADD COLUMN interrupt_epoch INTEGER NOT NULL DEFAULT 0;
