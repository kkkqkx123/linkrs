-- LDBC SNB schema + COPY script for Linkrs, translated from
-- graphdb-ben/lbug-ben/serialize.cypher (Ladybug DDL).
--
-- Translation rules applied here:
--   * One CREATE SPACE with vid_type=INT64, CSV ID column becomes the vid.
--   * Each Ladybug REL table maps to one Linkrs EDGE with an explicit
--     FROM tag TO tag pair. Tables that already share one endpoint pair
--     stay separate because ALTER EDGE ADD FROM never registers a new
--     physical table for checkpoint recovery.
--   * Like LSQB, reply/like/hasCreator families are already split per
--     endpoint pair upstream, so the mapping below is one to one.
--   * Vertex tags keep at least the id column; full property lists follow
--     the Ladybug column order minus the ID primary key.
--   * All CSVs are pipe-delimited; the linkrs-bench copy header rewrite
--     turns the first two edge columns into src/dst and strips :type
--     suffixes from Neo4j admin-import headers.
--
-- Large scale note: sf100 needs tens of GB of CSV. Run copy on the
-- exclusive bench machine; version.txt skips repeat imports.

CREATE SPACE IF NOT EXISTS ldbc (vid_type=INT64);
USE ldbc;

CREATE TAG IF NOT EXISTS Person(id: INT64, firstName: STRING, lastName: STRING, gender: STRING, birthday: DATE, creationDate: TIMESTAMP, locationIP: STRING, browserUsed: STRING, language: STRING, email: STRING);
CREATE TAG IF NOT EXISTS Forum(id: INT64, title: STRING, creationDate: TIMESTAMP);
CREATE TAG IF NOT EXISTS Post(id: INT64, imageFile: STRING, creationDate: TIMESTAMP, locationIP: STRING, browserUsed: STRING, language: STRING, content: STRING, length: INT64);
CREATE TAG IF NOT EXISTS Comment_(id: INT64, creationDate: TIMESTAMP, locationIP: STRING, browserUsed: STRING, content: STRING, length: INT64);
CREATE TAG IF NOT EXISTS Tag(id: INT64, name: STRING, url: STRING);
CREATE TAG IF NOT EXISTS Tagclass(id: INT64, name: STRING, url: STRING);
CREATE TAG IF NOT EXISTS Place(id: INT64, name: STRING, url: STRING, type: STRING);
CREATE TAG IF NOT EXISTS Organisation(id: INT64, type: STRING, name: STRING, url: STRING);

CREATE EDGE IF NOT EXISTS CONTAINEROF() FROM Forum TO Post;
CREATE EDGE IF NOT EXISTS COMMENT_HASCREATOR() FROM Comment_ TO Person;
CREATE EDGE IF NOT EXISTS POST_HASCREATOR() FROM Post TO Person;
CREATE EDGE IF NOT EXISTS HASINTEREST() FROM Person TO Tag;
CREATE EDGE IF NOT EXISTS HASMEMBER(joinDate: TIMESTAMP) FROM Forum TO Person;
CREATE EDGE IF NOT EXISTS HASMODERATOR() FROM Forum TO Person;
CREATE EDGE IF NOT EXISTS COMMENT_HASTAG() FROM Comment_ TO Tag;
CREATE EDGE IF NOT EXISTS FORUM_HASTAG() FROM Forum TO Tag;
CREATE EDGE IF NOT EXISTS POST_HASTAG() FROM Post TO Tag;
CREATE EDGE IF NOT EXISTS HASTYPE() FROM Tag TO Tagclass;
CREATE EDGE IF NOT EXISTS COMMENT_ISLOCATEDIN() FROM Comment_ TO Place;
CREATE EDGE IF NOT EXISTS ORGANISATION_ISLOCATEDIN() FROM Organisation TO Place;
CREATE EDGE IF NOT EXISTS PERSON_ISLOCATEDIN() FROM Person TO Place;
CREATE EDGE IF NOT EXISTS POST_ISLOCATEDIN() FROM Post TO Place;
CREATE EDGE IF NOT EXISTS ISPARTOF() FROM Place TO Place;
CREATE EDGE IF NOT EXISTS ISSUBCLASSOF() FROM Tagclass TO Tagclass;
CREATE EDGE IF NOT EXISTS KNOWS(creationDate: TIMESTAMP) FROM Person TO Person;
CREATE EDGE IF NOT EXISTS LIKES_COMMENT(creationDate: TIMESTAMP) FROM Person TO Comment_;
CREATE EDGE IF NOT EXISTS LIKES_POST(creationDate: TIMESTAMP) FROM Person TO Post;
CREATE EDGE IF NOT EXISTS REPLYOF_COMMENT() FROM Comment_ TO Comment_;
CREATE EDGE IF NOT EXISTS REPLYOF_POST() FROM Comment_ TO Post;
CREATE EDGE IF NOT EXISTS STUDYAT(classYear: INT64) FROM Person TO Organisation;
CREATE EDGE IF NOT EXISTS WORKAT(workFrom: INT64) FROM Person TO Organisation;

-- Vertices first (edge endpoints must exist).
COPY TAG Person FROM 'person_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Forum FROM 'forum_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Post FROM 'post_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Comment_ FROM 'comment_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Tag FROM 'tag_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Tagclass FROM 'tagclass_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Place FROM 'place_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY TAG Organisation FROM 'organisation_0_0.csv' WITH (HEADER true, DELIMITER '|');

COPY EDGE CONTAINEROF FROM 'forum_containerOf_post_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE COMMENT_HASCREATOR FROM 'comment_hasCreator_person_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE POST_HASCREATOR FROM 'post_hasCreator_person_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE HASINTEREST FROM 'person_hasInterest_tag_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE HASMEMBER FROM 'forum_hasMember_person_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE HASMODERATOR FROM 'forum_hasModerator_person_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE COMMENT_HASTAG FROM 'comment_hasTag_tag_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE FORUM_HASTAG FROM 'forum_hasTag_tag_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE POST_HASTAG FROM 'post_hasTag_tag_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE HASTYPE FROM 'tag_hasType_tagclass_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE COMMENT_ISLOCATEDIN FROM 'comment_isLocatedIn_place_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE ORGANISATION_ISLOCATEDIN FROM 'organisation_isLocatedIn_place_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE PERSON_ISLOCATEDIN FROM 'person_isLocatedIn_place_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE POST_ISLOCATEDIN FROM 'post_isLocatedIn_place_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE ISPARTOF FROM 'place_isPartOf_place_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE ISSUBCLASSOF FROM 'tagclass_isSubclassOf_tagclass_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE KNOWS FROM 'person_knows_person_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE LIKES_COMMENT FROM 'person_likes_comment_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE LIKES_POST FROM 'person_likes_post_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE REPLYOF_COMMENT FROM 'comment_replyOf_comment_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE REPLYOF_POST FROM 'comment_replyOf_post_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE STUDYAT FROM 'person_studyAt_organisation_0_0.csv' WITH (HEADER true, DELIMITER '|');
COPY EDGE WORKAT FROM 'person_workAt_organisation_0_0.csv' WITH (HEADER true, DELIMITER '|');
