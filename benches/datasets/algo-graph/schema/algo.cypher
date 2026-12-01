-- Algorithm-graph schema for Linkrs (Graph500 / LiveJournal / datagen-sf10k).
-- All three datasets project to one vertex label plus one edge label, so no
-- per-pair split is needed here. Weighted graphs carry a weight property.
--
--   * person(id: INT64) + knows() covers unweighted PageRank / WCC runs.
--   * person(id: INT64) + knows_weighted(weight: DOUBLE) covers WSHORTEST.
-- Load only the variant the benchmark needs; both share the same CSV shape
-- (first two columns are src/dst, third optional weight).

CREATE SPACE IF NOT EXISTS algo (vid_type=INT64);
USE algo;

CREATE TAG IF NOT EXISTS person(id: INT64);
CREATE EDGE IF NOT EXISTS knows() FROM person TO person;
CREATE EDGE IF NOT EXISTS knows_weighted(weight: DOUBLE) FROM person TO person;

-- Unweighted import (PageRank / WCC). Snap-derived CSVs carry no header
-- row and use comma separators, so COPY reads them raw with HEADER false.
COPY TAG person FROM 'person.csv' WITH (HEADER false, DELIMITER ',');
COPY EDGE knows FROM 'knows.csv' WITH (HEADER false, DELIMITER ',');

-- Weighted import (WSHORTEST). CSV shape: src,dst,weight, headerless.
-- COPY EDGE knows_weighted FROM 'knows_weighted.csv' WITH (HEADER false, DELIMITER ',');
--
-- Large imports: keep each COPY statement under the transaction staging
-- limit and the engine memory budget. Proven devs-machine sizes are 700K
-- rows per vertex chunk and 200K rows per edge chunk; split bigger CSVs
-- and list one COPY per chunk, vertices before edges. Imports needing more
-- headroom pass --max-memory-mb to linkrs-bench (default keeps engine
-- defaults). Snap-derived LiveJournal needs ~1400 chunks at these sizes.
