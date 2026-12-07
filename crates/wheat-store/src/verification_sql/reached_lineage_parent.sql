SELECT e.parent
FROM lineage_edges e
JOIN lineage_reached r ON r.view_id = e.parent
WHERE e.child = ?1
ORDER BY e.parent
LIMIT 1
