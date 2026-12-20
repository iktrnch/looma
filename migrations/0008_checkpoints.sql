CREATE TABLE checkpoints (
    issue TEXT PRIMARY KEY,
    data TEXT NOT NULL CHECK(json_valid(data))
);
INSERT INTO checkpoints (issue, data)
SELECT issue, json_remove(json_set(data,
    '$.feedback', CASE WHEN json_extract(job.data, '$.feedback') IS NOT NULL THEN coalesce(
        (SELECT external.effect FROM publications AS external
         WHERE external.id = json_extract(job.data, '$.feedback')),
        json_extract(job.data, '$.pending.body')
    ) END,
    '$.approved_spec', CASE WHEN json_extract(data, '$.evidence.review.verdict') = 'approved'
        AND json_extract(data, '$.evidence.review.head_sha') = json_extract(data, '$.head')
        AND json_extract(data, '$.evidence.review.base_sha') = json_extract(data, '$.base')
        THEN json_extract(data, '$.evidence.specification') END,
    '$.session', json_extract(data, '$.session[1]'),
    '$.last_ready', CASE WHEN EXISTS (
        SELECT 1 FROM json_each(job.data, '$.ready')
        WHERE value = json_extract(job.data, '$.head') || ':' || json_extract(job.data, '$.base')
    ) THEN json_array(json_extract(data, '$.head'), json_extract(data, '$.base')) END,
    '$.published_attempt', json(CASE WHEN json_extract(data, '$.stage') IN ('push', 'publish PR')
        OR json_extract(data, '$.pr.number') IS NOT NULL THEN 'true' ELSE 'false' END)
),
    '$.generation', '$.digest', '$.next', '$.retries', '$.epoch', '$.merge_base', '$.ready',
    '$.completed', '$.interrupted', '$.stage', '$.legacy', '$.evidence', '$.clarification.author'
) FROM issue_jobs AS job
WHERE generation = (SELECT max(generation) FROM issue_jobs WHERE issue = job.issue);

DROP TABLE issue_jobs;
DROP TABLE issue_dispatch;
DROP TABLE control;
DROP TABLE cancellations;
DROP TABLE attempts;
DROP TABLE publications;
DROP TABLE reviews;
DROP TABLE transitions;
