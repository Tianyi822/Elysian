INSERT INTO runtime_logs (id,at,level,source,message,bytes) VALUES
  (100,'2026-09-23T00:00:02.000Z','info','go','archived %_ label',10),
  (101,'2026-09-23T00:00:02.000Z','warning','go','archived %_\ label',13),
  (102,'2026-09-23T00:00:02.000Z','error','go','archived other label',16),
  (103,'2026-09-23T00:00:01.000Z','debug','go','earliest label',5);
INSERT INTO operation_logs (at,category,action,summary,result,http_status,bytes) VALUES
  ('2026-09-23T00:00:01.000Z','auth','登录面板','','success',200,9),
  ('2026-09-23T00:00:01.000Z','logs','清空运行日志','','failure',403,11);
INSERT INTO login_logs (at,ip,location,user_agent,status,bytes) VALUES
  ('2026-09-23T00:00:01.000Z','127.0.0.1','本机','fixture','success',20),
  ('2026-09-23T00:00:01.000Z','192.0.2.10','未知','fixture','failure',21);
