CREATE TABLE context_exclusions(kind TEXT NOT NULL,id TEXT NOT NULL,PRIMARY KEY(kind,id));
CREATE TABLE agent_record_rebuild(
 owner_kind TEXT NOT NULL,owner_id TEXT NOT NULL,old_digest TEXT NOT NULL,
 PRIMARY KEY(owner_kind,owner_id)
);

INSERT OR IGNORE INTO context_exclusions
 SELECT a.kind,a.id FROM wiki_artifacts a
 WHERE a.kind IN ('run','message','memory','workspace','model-request','operation','workflow','workflow-node','workflow-scope')
 AND (a.invalidated=1 OR EXISTS(SELECT 1 FROM wiki_dependencies d WHERE d.kind=a.kind AND d.id=a.id));
INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',a.run_id FROM wiki_artifacts a JOIN context_exclusions x ON x.kind=a.kind AND x.id=a.id WHERE a.run_id<>'';
INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',run_id FROM wiki_recalls WHERE json_array_length(document,'$.sources')>0;
INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',run_id FROM model_requests
 WHERE json_array_length(document,'$.wikiSources')>0;
INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',run_id FROM messages WHERE role='assistant' AND
 (json_array_length(document,'$.wikiSources')>0 OR json_extract(document,'$.quarantined')=1);
INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',run_id FROM operations
 WHERE json_extract(document,'$.capability.source')='wiki' AND state IN ('completed','unknown','waiting-task','dispatched');
INSERT OR IGNORE INTO context_exclusions
 SELECT 'message',id FROM messages WHERE role='assistant' AND
 (json_array_length(document,'$.wikiSources')>0 OR json_extract(document,'$.quarantined')=1
  OR EXISTS(SELECT 1 FROM context_exclusions x WHERE x.kind='run' AND x.id=messages.run_id));

INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',r.id FROM runs r WHERE r.state NOT IN ('succeeded','failed','cancelled','interrupted') AND
 (json_extract(r.document,'$.wikiStrategy')='navigation/v1'
  OR EXISTS(SELECT 1 FROM json_each(r.document,'$.snapshot.tools') t WHERE json_extract(t.value,'$.source')='wiki')
  OR EXISTS(SELECT 1 FROM json_each(r.document,'$.snapshot.materials') t WHERE json_extract(t.value,'$.source')='wiki')
  OR EXISTS(SELECT 1 FROM wiki_run_spaces w WHERE w.run_id=r.id AND json_array_length(w.document)>0)
  OR EXISTS(SELECT 1 FROM operations o WHERE o.run_id=r.id AND json_extract(o.document,'$.capability.source')='wiki'));

INSERT OR IGNORE INTO context_exclusions
 SELECT 'workflow',w.id FROM workflow_instances w
 WHERE EXISTS(SELECT 1 FROM wiki_visible_pages v WHERE v.owner_kind='workflow' AND v.owner_id=w.id)
 OR EXISTS(SELECT 1 FROM runs r JOIN context_exclusions x ON x.kind='run' AND x.id=r.id WHERE r.workflow_id=w.id)
 OR EXISTS(SELECT 1 FROM workflow_nodes n JOIN context_exclusions x ON x.kind='workflow-node' AND x.id=n.id WHERE n.workflow_id=w.id)
 OR EXISTS(SELECT 1 FROM workflow_scopes c JOIN context_exclusions x ON x.kind='workflow-scope' AND x.id=c.id WHERE c.workflow_id=w.id)
 OR EXISTS(SELECT 1 FROM wiki_artifacts a JOIN context_exclusions x ON x.kind=a.kind AND x.id=a.id
   WHERE a.kind IN ('memory','workspace') AND (a.task_id=json_extract(w.document,'$.taskId')
    OR EXISTS(SELECT 1 FROM workflow_scopes c WHERE c.workflow_id=w.id AND c.task_id=a.task_id)));
INSERT OR IGNORE INTO context_exclusions
 SELECT 'run',r.id FROM runs r JOIN context_exclusions x ON x.kind='workflow' AND x.id=r.workflow_id
 WHERE r.state NOT IN ('succeeded','failed','cancelled','interrupted');
