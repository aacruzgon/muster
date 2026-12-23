-- How long the lease a claim last got is, so a reader needn't assume the server's default: set
-- by the claim, and by each renewal or revival (docs/data-model.md, "The claim lease
-- migration"). A claim made before this migration has none, and holds none until its holder
-- next renews.
DEFINE FIELD IF NOT EXISTS claim.lease ON task TYPE option<string>;
