create table services (
    id text primary key, profile text not null, port integer not null,
    profile_json text, state text not null, share_key text, share_role text,
    started_at text not null
);
-- Insert order (effect scan) deliberately differs from distinct start order.
insert into services values
 ('m3', 'third', 8033, 'ctx-fail', 'running', 'quote''key', 'member', '2025-01-03'),
 ('m1', 'first', 8031, 'success-a', 'running', 'quote''key', 'member', '2025-01-01'),
 ('m4', 'fourth', 8034, 'slot-fail', 'running', 'quote''key', 'member', '2025-01-04'),
 ('m2', 'second', 8032, 'success-b', 'running', 'quote''key', 'member', '2025-01-02'),
 ('m5', 'fifth', 8035, 'malformed', 'running', 'quote''key', 'member', '2025-01-05'),
 ('m6', 'sixth', 8036, null, 'running', 'quote''key', 'member', '2025-01-06'),
 ('x1', 'wrong-state', 8051, 'unexpected', 'failed', 'quote''key', 'member', '2025-01-07'),
 ('x2', 'wrong-state', 8052, 'unexpected', 'starting', 'quote''key', 'member', '2025-01-08'),
 ('x3', 'wrong-state', 8053, 'unexpected', 'stopped', 'quote''key', 'member', '2025-01-09'),
 ('x4', 'wrong-role', 8054, 'unexpected', 'running', 'quote''key', 'server', '2025-01-10'),
 ('x5', 'wrong-role', 8055, 'unexpected', 'running', 'quote''key', null, '2025-01-11'),
 ('x6', 'wrong-role', 8056, 'unexpected', 'running', 'quote''key', 'Member', '2025-01-12'),
 ('x7', 'wrong-state', 8057, 'unexpected', 'Running', 'quote''key', 'member', '2025-01-13'),
 ('null', 'null-key', 8061, 'unexpected', 'running', null, 'member', '2025-01-14'),
 ('empty', 'empty-key', 8062, 'negative', 'running', '', 'member', '2025-01-15'),
 ('other', 'other-key', 8063, 'success-b', 'running', 'other', 'member', '2025-01-16'),
 ('p1', 'max', 8071, 'max', 'running', 'overflow', 'member', '2025-01-17'),
 ('p2', 'plus', 8072, 'plus', 'running', 'overflow', 'member', '2025-01-18'),
 ('p3', 'minus', 8073, 'minus', 'running', 'overflow', 'member', '2025-01-19'),
 ('n1', 'min', 8081, 'min', 'running', 'underflow', 'member', '2025-01-20'),
 ('n2', 'minus', 8082, 'minus', 'running', 'underflow', 'member', '2025-01-21'),
 ('n3', 'plus', 8083, 'plus', 'running', 'underflow', 'member', '2025-01-22'),
 ('r1', 'success', 8091, 'success-a', 'running', 'parse-refusal', 'member', '2025-01-23'),
 ('r2', 'parse-refusal', 8092, 'parse-refusal', 'running', 'parse-refusal', 'member', '2025-01-24'),
 ('r3', 'later', 8093, 'unexpected', 'running', 'parse-refusal', 'member', '2025-01-25');
