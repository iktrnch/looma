CREATE TABLE cooldowns(source TEXT PRIMARY KEY, until INTEGER NOT NULL);
CREATE INDEX transition_job ON transitions(issue, generation, id);
CREATE INDEX attempt_job ON attempts(issue, generation);
