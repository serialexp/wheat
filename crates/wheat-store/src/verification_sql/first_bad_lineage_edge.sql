-- The first lineage edge, in (parent, child) order, whose child is not a retained
-- view (1) or does not weigh more than its parent (0). Parents are retained views.
SELECT c.view_id IS NULL
FROM lineage_edges e
JOIN view_weights p ON p.view_id = e.parent
LEFT JOIN view_weights c ON c.view_id = e.child
WHERE c.view_id IS NULL OR c.weight <= p.weight
ORDER BY e.parent, e.child
LIMIT 1
