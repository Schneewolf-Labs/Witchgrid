create table services (
    id text primary key, pid integer not null, port integer not null,
    state text not null, share_key text, share_role text, started_at text not null
);
-- Distinct starts, scrambled inserts, competing roles, states and keys.
insert into services values
 ('new-failed', 12, 8012, 'failed', 'failed-key', 'server', '2025-01-06'),
 ('wrong-role', 35, 8035, 'running', 'quote''key', 'member', '2025-01-14'),
 ('older-running', 11, 8011, 'running', 'failed-key', 'server', '2025-01-05'),
 ('quoted-new', 22, 8022, 'running', 'quote''key', 'server', '2025-01-04'),
 ('other-key', 31, 8031, 'running', 'other', 'server', '2025-01-10'),
 ('quoted-old', 21, 8021, 'running', 'quote''key', 'server', '2025-01-03'),
 ('null-key', 32, 8032, 'running', null, 'server', '2025-01-11'),
 ('stopped', 33, 8033, 'stopped', 'quote''key', 'server', '2025-01-12'),
 ('starting', 34, 8034, 'starting', 'quote''key', 'server', '2025-01-13'),
 ('null-role', 36, 8036, 'running', 'quote''key', null, '2025-01-15'),
 ('case-role', 37, 8037, 'running', 'quote''key', 'Server', '2025-01-16'),
 ('case-state', 38, 8038, 'Running', 'quote''key', 'server', '2025-01-17'),
 ('older-failed', 20, 8020, 'failed', 'quote''key', 'server', '2025-01-02'),
 ('excluded-only', 39, 8039, 'stopped', 'excluded', 'server', '2025-01-18');
