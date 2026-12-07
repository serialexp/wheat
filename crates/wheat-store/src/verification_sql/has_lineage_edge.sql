SELECT EXISTS (SELECT 1 FROM lineage_edges WHERE parent = ?1 AND child = ?2)
