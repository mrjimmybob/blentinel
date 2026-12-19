-- Probe lifecycle (ROADMAP M2-16, D-116): an incident can end without a
-- recovery, when its probe (or its check) is deleted. It still counts as
-- downtime up to that moment, but not in MTTR: a deletion is not a recovery.
ALTER TABLE incidents ADD COLUMN recovered INTEGER NOT NULL DEFAULT 1; -- 0: ended by a deletion
