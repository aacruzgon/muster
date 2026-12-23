-- What a run's or a decision's notice says after its task, such as `pr: ci → audit (head
-- 3f2a1c9)`, the answer, or why a run was sent back (docs/notices.md, "Notice kinds"). Notices
-- written before have none.
DEFINE FIELD IF NOT EXISTS detail ON notice TYPE option<string>;
