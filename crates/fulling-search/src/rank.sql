-- Only current, fully authorized publications enter ranking.
WITH permitted AS MATERIALIZED (
    SELECT s.*
    FROM search_sources s JOIN search_heads h USING (tenant_id, resource_id, version)
    WHERE h.active AND s.tenant_id = $1 AND s.resource_id = ANY($2)
      AND ($3::text IS NULL OR evidence_id = $3)
), ranked AS (
    SELECT p.*, strpos(lower(body), lower($4)) AS pos, m.n, m.first_pos
    FROM permitted p
    CROSS JOIN LATERAL (
        SELECT count(*) AS n, min(i) AS first_pos
        FROM (
            SELECT strpos(lower(p.body), lower(t)) AS i
            FROM unnest($5::text[]) t
        ) hits WHERE i > 0
    ) m
)
SELECT resource_id, version, evidence_id, locator,
       CASE WHEN $3 IS NOT NULL THEN body
            ELSE substr(body, greatest(1, coalesce(nullif(pos, 0), first_pos) - 60), 600)
       END AS excerpt
FROM ranked
WHERE pos > 0 OR n > 0
ORDER BY (pos > 0) DESC, n DESC, evidence_id COLLATE "C"
LIMIT $6 OFFSET $7
