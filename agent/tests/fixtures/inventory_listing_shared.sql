-- Applied to a private copy of inventory_listing_storage.sql.
-- Deliberately vary row.share_role independently of the supplied view role.
delete from services;
insert into services (id, profile, model_path, pid, port, log_path, args_json,
    started_at, profile_version, state, profile_json, gpus_json, stopped_at,
    share_key, share_role, vram_json, vram_measured_at) values
 ('server-up','server','/model',10,8001,'/log','[]','2025-01-18',1,'running',null,'[1]',null,'key','server','{"1":4}','2025-01-22'),
 ('skip','skip','/model',999,8002,'/log','[]','2025-01-17',null,'stopped',null,null,'2025-01-19','key','member','{"2":2147483647,"0":1}',null),
 ('linger-up','linger','/model',999,8003,'/log','[]','2025-01-16',null,'stopped',null,null,'2025-01-19','key','member',null,null),
 ('linger-down','linger','/model',999,8004,'/log','[]','2025-01-15',null,'stopped',null,null,'2025-01-19','key','member',null,null),
 ('linger-server','linger','/model',999,8005,'/log','[]','2025-01-14',null,'stopped',null,null,'2025-01-19','key','server',null,null),
 ('member-up','member','/model',999,8006,'/log','[]','2025-01-13',null,'running','{"binary":"local"}',null,null,'key','member',null,null),
 ('member-down','member','/model',999,8007,'/log','[]','2025-01-12',null,'running',null,null,null,'key','member',null,null),
 ('foreign-up','member','/model',10,8008,'/log','[]','2025-01-11',null,'running',null,null,null,'key','server',null,null),
 ('foreign-down','member','/model',10,8009,'/log','[]','2025-01-10',null,'running',null,null,null,'key','other',null,null),
 ('server-down','server','/model',40,8010,'/log','[]','2025-01-09',null,'failed',null,null,null,'key','member',null,null),
 ('null-member','ordinary','/model',10,8011,'/log','[]','2025-01-08',null,'running',null,null,null,'key','member',null,null),
 ('null-down','ordinary','/model',40,8012,'/log','[]','2025-01-07',null,'failed',null,null,null,null,null,null,null),
 ('later','later','/model',999,8013,'/log','[]','2025-01-06',null,'running',null,null,null,'key','member','{"0":2}',null),
 ('trailing','trailing','/model',10,8014,'/log','[]','2025-01-05',null,'running',null,null,null,null,null,null,null),
 ('dead','dead','/model',10,8015,'/log','[]','2025-01-20',null,'dead',null,null,null,'key','server','{"2":2147483647,"0":1}',null);
