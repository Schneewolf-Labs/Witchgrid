-- Running member capacity follows insertion order; displayed members follow start order.
delete from services;
insert into services (id, profile, model_path, pid, port, log_path, args_json,
    started_at, state, profile_json, gpus_json, stopped_at, share_key, share_role, vram_json) values
 ('member-b','second','/model',999,8002,'/log','[]','2025-01-12','running','ctx-fail',null,null,'key','member',null),
 ('member-a','first','/model',999,8001,'/log','[]','2025-01-11','running','success-a',null,null,'key','member',null),
 ('member-bad','invalid','/model',10,8003,'/log','[]','2025-01-10','running','slot-fail',null,null,'key','member',null),
 ('member-other','other','/model',10,8004,'/log','[]','2025-01-09','running','success-b',null,null,'other','member',null),
 ('server','server','/model',10,9000,'/log','[]','2025-01-18','running','full','[1]',null,'key','server','{"1":4}'),
 ('skip','skip','/model',40,9001,'/log','[]','2025-01-17','stopped','parse-refusal',null,'2025-01-19','key','server','{"2":2147483647,"0":1}'),
 ('linger','linger','/model',999,9002,'/log','[]','2025-01-16','stopped','partial',null,'2025-01-19',null,'server',null),
 ('failed','failed','/model',40,9003,'/log','[]','2025-01-15','failed','absent',null,null,'other','server',null),
 ('linger-member','member','/model',999,8005,'/log','[]','2025-01-14','stopped','success-b',null,'2025-01-19','key','other',null),
 ('null','ordinary','/model',10,8006,'/log','[]','2025-01-13','running',null,null,null,null,null,null),
 ('dead','dead','/model',10,9004,'/log','[]','2025-01-20','dead','parse-refusal',null,null,'key','server',null);
-- Keep row_binary's input in its qualified simple-object boundary while
-- the supplied parsing fixture independently associates typed metadata.
update services set profile_json = '{"fixture":"' || profile_json || '"}' where profile_json is not null;
