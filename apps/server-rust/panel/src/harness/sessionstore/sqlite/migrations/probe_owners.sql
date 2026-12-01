DROP TRIGGER IF EXISTS agent_record_batch_task;
DROP TRIGGER IF EXISTS agent_record_mark_dirty;
CREATE TABLE agent_record_outbox_v9 (
 seq INTEGER PRIMARY KEY AUTOINCREMENT,
 owner_kind TEXT NOT NULL CHECK(owner_kind IN ('session','batch-run','mcp-probe')),
 owner_id TEXT NOT NULL, fact_type TEXT NOT NULL, fact_key TEXT NOT NULL,
 action TEXT NOT NULL CHECK(action IN ('snapshot','insert','update')), document TEXT NOT NULL);
INSERT INTO agent_record_outbox_v9 SELECT * FROM agent_record_outbox ORDER BY seq;
DROP TABLE agent_record_outbox;
ALTER TABLE agent_record_outbox_v9 RENAME TO agent_record_outbox;
CREATE INDEX agent_record_owner ON agent_record_outbox(owner_kind,owner_id,seq);
CREATE TRIGGER agent_record_mark_dirty AFTER INSERT ON agent_record_outbox BEGIN
 INSERT INTO agent_record_dirty(owner_kind,owner_id)
 SELECT NEW.owner_kind,NEW.owner_id WHERE NOT EXISTS(
  SELECT 1 FROM agent_record_dirty WHERE owner_kind=NEW.owner_kind AND owner_id=NEW.owner_id);
END;
