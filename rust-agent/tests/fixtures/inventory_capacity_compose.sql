-- Additional typed intent edge cases on the existing shared-server schema.
insert into services values
 ('c1', 'absent-intent', 8101, 'absent', 'running', 'capacity', 'member', '2025-02-01'),
 ('c2', 'null-intent', 8102, 'null-intent', 'running', 'capacity', 'member', '2025-02-02'),
 ('c3', 'empty-intent', 8103, 'empty-intent', 'running', 'capacity', 'member', '2025-02-03'),
 ('c4', 'null-slots', 8104, 'null-slots', 'running', 'capacity', 'member', '2025-02-04'),
 ('c5', 'null-context', 8105, 'null-context', 'running', 'capacity', 'member', '2025-02-05'),
 ('c6', 'overflow-context', 8106, 'overflow-context', 'running', 'capacity', 'member', '2025-02-06'),
 ('c7', 'negative-context', 8107, 'negative-context', 'running', 'capacity', 'member', '2025-02-07'),
 ('c8', 'zero-context', 8108, 'zero-context', 'running', 'capacity', 'member', '2025-02-08'),
 ('c9', 'late-success', 8109, 'success-b', 'running', 'capacity', 'member', '2025-02-09');
