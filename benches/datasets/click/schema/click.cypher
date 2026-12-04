-- ClickBench hits schema for Linkrs, translated from
-- graphdb-ben/lbug-ben/click/create.cypher (Ladybug DDL).
--
-- Source CSV facts (see that directory): hits.csv is headerless,
-- comma-delimited, 105 data columns with no ID column (Ladybug SERIAL
-- is a generated row number, not imported). It contains quoted newlines;
-- the sequential COPY reader handles them, so no parallel-split import.
-- Staging prepends the 1-based row number as column 0, which becomes
-- the vid and matches Ladybug SERIAL order; chunk splits must follow
-- logical CSV records, never physical lines.
--
-- Type mapping applied here:
--   * Staged column 0 (row number) -> Linkrs vid (SPACE vid_type=INT64).
--   * INT16 -> INT (Linkrs has SmallInt/Int/BigInt only).
--   * INT128 -> STRING. Linkrs has no 128-bit integer; the six INT128
--     columns (WatchID, UserID, FUniqID, ParamPrice, RefererHash,
--     URLHash) keep exact decimal text so COUNT DISTINCT and equality
--     filters stay correct. Queries needing integer arithmetic on
--     those columns are skipped (see ../skip.txt).
--   * INT64/STRING/DATE/TIMESTAMP map one to one.
-- Large scale note: ~100M rows need chunked COPY (see algo-graph
-- schema notes) on an exclusive machine; the row cap and memory
-- budget bind long before the file ends.

CREATE SPACE IF NOT EXISTS click (vid_type=INT64);
USE click;

CREATE TAG IF NOT EXISTS hits(
    RowId: INT64,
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
    ResolutionDepth: INT,
    FlashMajor: INT,
    FlashMinor: INT,
    FlashMinor2: STRING,
    NetMajor: INT,
    NetMinor: INT,
    UserAgentMajor: INT,
    UserAgentMinor: STRING,
    CookieEnable: INT,
    JavascriptEnable: INT,
    IsMobile: INT,
    MobilePhone: INT,
    MobilePhoneModel: STRING,
    Params: STRING,
    IPNetworkID: INT64,
    TraficSourceID: INT,
    SearchEngineID: INT,
    SearchPhrase: STRING,
    AdvEngineID: INT,
    IsArtifical: INT,
    WindowClientWidth: INT,
    WindowClientHeight: INT,
    ClientTimeZone: INT,
    ClientEventTime: TIMESTAMP,
    SilverlightVersion1: INT,
    SilverlightVersion2: INT,
    SilverlightVersion3: INT64,
    SilverlightVersion4: INT,
    PageCharset: STRING,
    CodeVersion: INT64,
    IsLink: INT,
    IsDownload: INT,
    IsNotBounce: INT,
    FUniqID: STRING,
    OriginalURL: STRING,
    HID: INT64,
    IsOldCounter: INT,
    IsEvent: INT,
    IsParameter: INT,
    DontCountHits: INT,
    WithHash: INT,
    HitColor: STRING,
    LocalEventTime: TIMESTAMP,
    Age: INT,
    Sex: INT,
    Income: INT,
    Interests: INT,
    Robotness: INT,
    RemoteIP: INT64,
    WindowName: INT64,
    OpenerName: INT64,
    HistoryLength: INT,
    BrowserLanguage: STRING,
    BrowserCountry: STRING,
    SocialNetwork: STRING,
    SocialAction: STRING,
    HTTPError: INT,
    SendTiming: INT64,
    DNSTiming: INT64,
    ConnectTiming: INT64,
    ResponseStartTiming: INT64,
    ResponseEndTiming: INT64,
    FetchTiming: INT64,
    SocialSourceNetworkID: INT,
    SocialSourcePage: STRING,
    ParamPrice: STRING,
    ParamOrderID: STRING,
    ParamCurrency: STRING,
    ParamCurrencyID: INT,
    OpenstatServiceName: STRING,
    OpenstatCampaignID: STRING,
    OpenstatAdID: STRING,
    OpenstatSourceID: STRING,
    UTMSource: STRING,
    UTMMedium: STRING,
    UTMCampaign: STRING,
    UTMContent: STRING,
    UTMTerm: STRING,
    FromTag: STRING,
    HasGCLID: INT,
    RefererHash: STRING,
    URLHash: STRING,
    CLID: INT64
);

COPY TAG hits FROM 'hits.csv' WITH (HEADER false, DELIMITER ',');
