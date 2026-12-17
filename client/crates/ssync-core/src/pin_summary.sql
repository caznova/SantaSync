-- A row represents a visible file contributing to one explicit pin. Nested
-- explicit pins have independent totals; these are logical, not blob bytes.
CREATE TABLE pin_member(file BLOB NOT NULL,pin BLOB NOT NULL,size INTEGER NOT NULL,local INTEGER NOT NULL,
    PRIMARY KEY(file,pin)) WITHOUT ROWID;
CREATE INDEX members_of_pin ON pin_member(pin);
CREATE INDEX pins_by_name ON pins(display,id) WHERE visible=1;
CREATE TRIGGER count_pin AFTER INSERT ON pins WHEN new.visible BEGIN UPDATE totals SET pins=pins+1; END;
CREATE TRIGGER uncount_pin AFTER DELETE ON pins BEGIN
    DELETE FROM pin_member WHERE pin=old.id;
    UPDATE totals SET pins=pins-old.visible;
END;
CREATE TRIGGER show_pin AFTER UPDATE OF visible ON pins WHEN old.visible!=new.visible BEGIN
    UPDATE totals SET pins=pins+new.visible-old.visible; END;
CREATE TRIGGER pin_display AFTER UPDATE OF visible,display ON nodes
WHEN (new.visible,new.display)!=(old.visible,old.display) BEGIN
    UPDATE pins SET visible=new.visible,display=new.display WHERE id=new.id;
END;
CREATE TRIGGER member_insert AFTER INSERT ON pin_member BEGIN
    UPDATE pins SET files=files+1,bytes=bytes+new.size,full=full+(new.size=new.local),local=local+new.local WHERE id=new.pin;
END;
CREATE TRIGGER member_delete AFTER DELETE ON pin_member BEGIN
    UPDATE pins SET files=files-1,bytes=bytes-old.size,full=full-(old.size=old.local),local=local-old.local WHERE id=old.pin;
END;
CREATE TRIGGER member_update AFTER UPDATE OF size,local ON pin_member BEGIN
    UPDATE pins SET bytes=bytes+new.size-old.size,full=full+(new.size=new.local)-(old.size=old.local),local=local+new.local-old.local WHERE id=new.pin;
END;
CREATE VIEW refresh_member AS SELECT file FROM pin_member;
CREATE TRIGGER find_memberships INSTEAD OF INSERT ON refresh_member BEGIN
    DELETE FROM pin_member WHERE file=new.file;
    INSERT INTO pin_member(file,pin,size,local)
    WITH RECURSIVE ancestors(id) AS (
        SELECT id FROM nodes WHERE id=new.file AND kind=2 AND visible=1 AND covered=1
        UNION ALL SELECT n.parent FROM nodes n JOIN ancestors a ON n.id=a.id
    ) SELECT new.file,p.id,n.size,n.local_bytes FROM ancestors a JOIN pins p ON p.id=a.id JOIN nodes n ON n.id=new.file;
END;
CREATE TRIGGER pinned_file_added AFTER INSERT ON nodes WHEN new.kind=2 AND new.covered AND new.visible BEGIN
    INSERT INTO refresh_member VALUES(new.id); END;
CREATE TRIGGER pinned_file_moved AFTER UPDATE OF visible,covered,parent ON nodes
WHEN new.kind=2 AND ((old.visible AND old.covered) OR (new.visible AND new.covered)) AND
    (new.parent,new.visible,new.covered)!=(old.parent,old.visible,old.covered) BEGIN
    INSERT INTO refresh_member VALUES(new.id); END;
CREATE TRIGGER pinned_file_size AFTER UPDATE OF size,local_bytes ON nodes
WHEN new.kind=2 AND new.visible AND new.covered AND (new.size,new.local_bytes)!=(old.size,old.local_bytes) BEGIN
    UPDATE pin_member SET size=new.size,local=new.local_bytes WHERE file=new.id; END;

-- Rank-select index for arbitrary offsets. A rename, visibility change or pin
-- toggle queues only that id; flush the projection before the page/pin commit.
CREATE TABLE pin_rank(pin BLOB UNIQUE,key BLOB,pivot INTEGER,lo INTEGER,hi INTEGER,size INTEGER NOT NULL);
CREATE TABLE dirty_rank(id BLOB PRIMARY KEY) WITHOUT ROWID;
CREATE TRIGGER rank_insert AFTER INSERT ON pins BEGIN INSERT INTO dirty_rank VALUES(new.id) ON CONFLICT DO NOTHING; END;
CREATE TRIGGER rank_delete AFTER DELETE ON pins BEGIN INSERT INTO dirty_rank VALUES(old.id) ON CONFLICT DO NOTHING; END;
CREATE TRIGGER rank_update AFTER UPDATE OF visible,display ON pins WHEN (old.visible,old.display)!=(new.visible,new.display) BEGIN
    INSERT INTO dirty_rank VALUES(new.id) ON CONFLICT DO NOTHING; END;
