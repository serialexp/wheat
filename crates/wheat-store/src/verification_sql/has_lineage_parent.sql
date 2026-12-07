SELECT EXISTS (SELECT 1 FROM lineage_edges WHERE child = ?1)
