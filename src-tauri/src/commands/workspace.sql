-- @schema
CREATE TABLE IF NOT EXISTS update_workspace (
 generation TEXT PRIMARY KEY NOT NULL, receipt TEXT UNIQUE, version TEXT NOT NULL,
 build TEXT NOT NULL, phase TEXT NOT NULL CHECK(phase IN ('prepared','bound','consumed','cancelled')),
 expires INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS update_workspace_pending ON update_workspace(phase) WHERE phase='prepared';
-- @reserve
INSERT INTO update_workspace VALUES(?1,NULL,?2,?3,'prepared',?4)
ON CONFLICT(generation) DO UPDATE SET expires=update_workspace.expires
 WHERE phase='prepared' AND version=?2 AND build=?3
ON CONFLICT DO NOTHING RETURNING generation;
-- @expire
UPDATE update_workspace SET phase='cancelled' WHERE phase='prepared' AND expires<=?1 RETURNING generation;
-- @cancel
UPDATE update_workspace SET phase='cancelled' WHERE generation=?1 AND phase='prepared' RETURNING generation;
-- @bind
UPDATE update_workspace SET receipt=?1,phase='bound' WHERE generation=?2 AND version=?3 AND build=?4 AND expires>?5 AND phase='prepared'
 AND EXISTS(SELECT 1 FROM update_install_receipts WHERE id=?1 AND target_version=?3 AND target_build=?4 AND status='install_started') RETURNING generation;
-- @claim
SELECT generation FROM update_workspace WHERE receipt=?1 AND version=?2 AND build=?3 AND phase='bound' AND expires>?4 AND expires<=?4+86400
 AND EXISTS(SELECT 1 FROM update_install_receipts WHERE id=?1 AND target_version=?2 AND target_build=?3 AND status='applied');
-- @ack
UPDATE update_workspace SET phase='consumed' WHERE receipt=?1 AND generation=?2 AND phase='bound' RETURNING generation;
