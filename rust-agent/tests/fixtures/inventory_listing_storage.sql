create table services (
    id text primary key, profile text not null, model_path text not null,
    pid integer not null, port integer not null, log_path text not null,
    args_json text not null, started_at text not null, profile_version integer,
    state text not null default 'running', profile_json text, gpus_json text,
    tensor_split_json text, restart_count integer not null default 0,
    stopped_at text, share_key text, share_role text,
    vram_json text, vram_measured_at text
);
-- Deliberately scrambled insertion order and distinct started_at values.
insert into services (id, profile, model_path, pid, port, log_path, args_json,
    started_at, profile_version, state, profile_json, gpus_json, stopped_at,
    share_key, share_role, vram_json, vram_measured_at) values
 ('later','later-profile','/models/later',50,8050,'/logs/later','[]','2025-01-04',5,'running','{"binary":"local"}','[2]',null,null,null,'{"9":9}','old'),
 ('dead','dead-profile','/models/dead',70,8070,'/logs/dead','[]','2025-01-10',null,'dead',null,null,null,null,null,'{"2":2147483647,"0":1}',null),
 ('first','first-profile','/models/first',10,8010,'/logs/first','[]','2025-01-08',1,'running','{"binary":"local"}','[3,1]',null,null,null,'{"9":9}','old'),
 ('trailing','trailing-profile','/models/trailing',60,8060,'/logs/trailing','[]','2025-01-03',null,'running',null,'[]',null,'key','member','null','2025-01-20 00:00:00'),
 ('skip','skip-profile','/models/skip',20,8020,'/logs/skip','[]','2025-01-07',null,'stopped','{"binary":"local"}',null,'2025-01-09',null,null,'{"2":2147483647,"0":1}',null),
 ('failed','failed-profile','/models/failed',40,8040,'/logs/failed','[]','2025-01-05',null,'failed',null,'',null,null,null,null,null),
 ('linger','linger-profile','/models/linger',30,8030,'/logs/linger','[]','2025-01-06',3,'stopped','{"binary":null}','null','2025-01-11',null,null,'{}','2025-01-21 00:00:00'),
 ('starting','starting-profile','/models/starting',80,8080,'/logs/starting','[]','2025-01-09',null,'starting',null,null,null,null,null,'{"2":2147483647,"0":1}',null),
 ('case','case-profile','/models/case',90,8090,'/logs/case','[]','2025-01-02',null,'Running',null,null,null,null,null,'{"2":2147483647,"0":1}',null);
