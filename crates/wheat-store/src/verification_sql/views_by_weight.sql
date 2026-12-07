-- A keyset page of retained views in weight order, after (?1, ?2) when given.
SELECT weight, view_id
FROM view_weights
WHERE ?1 IS NULL OR (weight, view_id) > (?1, ?2)
ORDER BY weight, view_id
LIMIT ?3
