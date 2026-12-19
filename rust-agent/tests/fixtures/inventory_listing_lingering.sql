-- Apply after the inherited typed server/member fixture.
update services set pid = 31, stopped_at = 'unparseable' where id = 'linger';
update services set share_role = 'member', stopped_at = '1900-01-01', profile_json = '{"binary":42}' where id = 'linger-member';
update services set profile_json = '{"binary":false}' where id = 'skip';
insert into services (id, profile, model_path, pid, port, log_path, args_json,
    started_at, state, profile_json, gpus_json, stopped_at, vram_json) values
 ('local-ok','local-ok','/model',32,9032,'/log','[]','2025-01-28','stopped','{"binary":"local"}','[2]','unparseable','{"2":3}'),
 ('local-dead','local-dead','/model',33,9033,'/log','[]','2025-01-27','stopped','{"binary":"local"}',null,'unparseable','{"2":2147483647,"0":1}'),
 ('remote-dead','remote-dead','/model',34,9034,'/log','[]','2025-01-26','stopped','{"binary":"remote-dead"}',null,'unparseable','{"2":2147483647,"0":1}'),
 ('unhealthy','unhealthy','/model',35,9035,'/log','[]','2025-01-25','stopped','{"binary":"unhealthy"}',null,'unparseable','{"2":2147483647,"0":1}'),
 ('self','self','/model',999,9036,'/log','[]','2025-01-24','stopped','{"binary":[]}',null,'unparseable','{"2":2147483647,"0":1}'),
 ('low','low','/model',1,9037,'/log','[]','2025-01-23','stopped','{"binary":{}}',null,'unparseable','{"2":2147483647,"0":1}'),
 ('old','old','/model',36,9038,'/log','[]','2025-01-22','stopped','{"binary":true}',null,'2025-01-23','{"2":2147483647,"0":1}');
