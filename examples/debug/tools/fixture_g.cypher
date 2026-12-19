CREATE SPACE IF NOT EXISTS algo (vid_type=INT64);
USE algo;
CREATE TAG IF NOT EXISTS person(id: INT64);
CREATE EDGE IF NOT EXISTS knows() FROM person TO person;
COPY TAG person FROM 'person.csv' WITH (HEADER false, DELIMITER ',');
COPY EDGE knows FROM 'knows.csv' WITH (HEADER false, DELIMITER ',');
CHECKPOINT;
