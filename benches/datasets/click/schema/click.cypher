-- ClickBench hits schema for Linkrs, translated from
-- graphdb-ben/lbug-ben/click/create.cypher (Ladybug DDL).
--
-- Type mapping applied here:
--   * INT16 -> INT (Linkrs has SmallInt/Int/BigInt only).
--   * INT64 -> INT64, STRING -> STRING, TIMESTAMP -> TIMESTAMP, Date -> DATE.
--   * INT128 -> STRING. Linkrs has no 128-bit integer; the five INT128
--     columns (WatchID, UserID, FUniqID, ParamPrice, RefererHash, URLHash)
--     keep exact decimal text so COUNT DISTINCT and equality filters stay
--     correct. Aggregations that need integer arithmetic on those columns
--     are skipped (see ../skip.txt).
--   * SERIAL ID -> Linkrs vid. The hits table uses SPACE vid_type=INT64 and
--     the CSV ID column becomes the vid, matching the Person pattern.
--   * hits.csv is comma-delimited and contains quoted newlines. Ladybug
--     forces PARALLEL=false for this reason. Preprocess quoted newlines
--     away (or import with a small BATCH_SIZE single-threaded run) before
--     COPY; record the preprocessing step in the parity report.
--   * The column list below covers the q1-q10 hot path. The remaining
--     ClickBench columns follow the same mechanical mapping; extend this
--     file column by column instead of blocking the first comparison.

CREATE SPACE IF NOT EXISTS click (vid_type=INT64);
USE click;

CREATE TAG IF NOT EXISTS hits(
    WatchID: STRING,
    JavaEnable: INT,
    Title: STRING,
    GoodEvent: INT,
    EventTime: TIMESTAMP,
    EventDate: DATE,
    CounterID: INT64,
    ClientIP: INT64,
    RegionID: INT64,
    UserID: STRING,
    CounterClass: INT,
    OS: INT,
    UserAgent: INT,
    URL: STRING,
    Referer: STRING,
    IsRefresh: INT,
    RefererCategoryID: INT,
    RefererRegionID: INT64,
    URLCategoryID: INT,
    URLRegionID: INT64,
    ResolutionWidth: INT,
    ResolutionHeight: INT,
    MobilePhone: INT,
    MobilePhoneModel: STRING,
    SearchPhrase: STRING,
    SearchEngineID: INT,
    AdvEngineID: INT,
    ClientEventTime: TIMESTAMP,
    URLHash: STRING,
    RefererHash: STRING,
    TraficSourceID: INT,
    DontCountHits: INT
);

COPY TAG hits FROM 'hits.csv' WITH (HEADER true, DELIMITER ',');
