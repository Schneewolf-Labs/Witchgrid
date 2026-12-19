create table services (
    id text primary key, profile text not null, pid integer not null,
    port integer not null, state text not null default 'running',
    gpus_json text, profile_json text, share_role text, share_key text,
    stopped_at text, started_at text not null, vram_json text, vram_measured_at text
);
insert into services values
 ('first', 'first', 10, 8010, 'running', '[]', '{"binary":"local"}', null, null, null, '2020-01-09', '{"9":99}', 'old-first'),
 ('second', 'second', 20, 8020, 'running', '[]', '{"binary":"local"}', null, null, null, '2020-01-08', '{"8":88}', 'old-second'),
 ('empty', 'empty', 30, 8030, 'stopped', '[]', '{"binary":"local"}', null, null, 'now', '2020-01-07', '{"7":77}', 'old-empty'),
 ('member', 'member', 40, 8040, 'running', '[]', null, 'member', 'shared', null, '2020-01-06', '{"6":66}', 'old-member'),
 ('dead', 'dead', 50, 8050, 'dead', '[]', null, null, null, null, '2020-01-05', '{"5":55}', 'old-dead'),
 ('failed', 'failed', 60, 8060, 'failed', null, null, null, null, null, '2020-01-04', null, null),
 ('pid-one', 'pid-one', 1, 8001, 'running', '[]', null, null, null, null, '2020-01-03', 'null', 'old-pid-one'),
 ('agent', 'agent', 999, 8999, 'running', '[]', null, null, null, null, '2020-01-02', '{"3":33}', 'old-agent'),
 ('expired', 'expired', 70, 8070, 'stopped', '[]', '{"binary":"local"}', null, null, '2020-01-01', '2020-01-01', '{"2":22}', 'old-expired');
