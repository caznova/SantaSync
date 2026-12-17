-- Incremental projections of the reducer/catalogue. Every trigger below runs in
-- the transaction which changed the corresponding fact (including recovery).
CREATE TABLE totals(singleton INTEGER PRIMARY KEY CHECK(singleton=1), content INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0, thumbs INTEGER NOT NULL DEFAULT 0, files INTEGER NOT NULL DEFAULT 0,
    missing INTEGER NOT NULL DEFAULT 0, pins INTEGER NOT NULL DEFAULT 0,rank_root INTEGER);
INSERT INTO totals(singleton) VALUES(1);

-- Refresh one physical object's protection. Counting physical bytes is distinct
-- from counting the logical bytes of each covered version.
CREATE VIEW classify AS SELECT l.blob, (EXISTS(SELECT 1 FROM chunks c JOIN nodes n ON n.id=c.node
    WHERE c.blob=l.blob AND n.visible=1 AND n.covered=1) OR EXISTS(SELECT 1 FROM nodes n
    WHERE n.thumb=l.blob AND n.visible=1 AND n.covered=1)) AS protected FROM local l;
CREATE TRIGGER class_refresh INSTEAD OF INSERT ON classify BEGIN
    UPDATE local SET protected=(SELECT protected FROM classify WHERE blob=new.blob),
        thumb=CASE WHEN EXISTS(SELECT 1 FROM chunks WHERE blob=new.blob) THEN 0
                   WHEN EXISTS(SELECT 1 FROM nodes WHERE thumb=new.blob) THEN 1 ELSE thumb END WHERE blob=new.blob;
END;
CREATE TRIGGER physical_insert AFTER INSERT ON local BEGIN
    UPDATE totals SET content=content+new.bytes*(1-new.thumb),thumbs=thumbs+new.bytes*new.thumb,
        pinned=pinned+new.bytes*(1-new.thumb)*new.protected;
    INSERT INTO classify(blob) VALUES(new.blob);
END;
CREATE TRIGGER physical_delete AFTER DELETE ON local BEGIN
    UPDATE totals SET content=content-old.bytes*(1-old.thumb),thumbs=thumbs-old.bytes*old.thumb,
        pinned=pinned-old.bytes*(1-old.thumb)*old.protected;
END;
CREATE TRIGGER physical_update AFTER UPDATE OF bytes,protected,thumb ON local
WHEN (new.bytes,new.protected,new.thumb)!=(old.bytes,old.protected,old.thumb) BEGIN
    UPDATE totals SET content=content+new.bytes*(1-new.thumb)-old.bytes*(1-old.thumb),
        thumbs=thumbs+new.bytes*new.thumb-old.bytes*old.thumb,
        pinned=pinned+new.bytes*(1-new.thumb)*new.protected-old.bytes*(1-old.thumb)*old.protected;
END;
CREATE TRIGGER classify_chunk_added AFTER INSERT ON chunks WHEN new.blob IN (SELECT blob FROM local) BEGIN
    INSERT INTO classify(blob) VALUES(new.blob); END;
CREATE TRIGGER classify_chunk_deleted AFTER DELETE ON chunks WHEN old.blob IN (SELECT blob FROM local) BEGIN
    INSERT INTO classify(blob) VALUES(old.blob); END;
CREATE TRIGGER classify_thumb_added AFTER INSERT ON nodes WHEN new.thumb IN (SELECT blob FROM local) BEGIN
    INSERT INTO classify(blob) VALUES(new.thumb); END;
CREATE TRIGGER classify_refs_changed AFTER UPDATE OF visible,covered,thumb ON nodes
WHEN new.kind=2 AND (new.visible*new.covered!=old.visible*old.covered OR new.thumb IS NOT old.thumb) BEGIN
    INSERT INTO classify(blob) SELECT blob FROM chunks WHERE node=new.id AND blob IN (SELECT blob FROM local)
        UNION SELECT new.thumb WHERE new.thumb IN (SELECT blob FROM local) UNION SELECT old.thumb WHERE old.thumb IN (SELECT blob FROM local);
END;

-- Index only unfinished files. pin_work describes the authoritative predicate;
-- refresh by primary key, never by scanning the rest of the covered tree.
CREATE TABLE queued(id BLOB PRIMARY KEY, missing INTEGER NOT NULL) WITHOUT ROWID;
CREATE VIEW refresh_work AS SELECT id FROM queued;
CREATE TRIGGER refresh_one INSTEAD OF INSERT ON refresh_work BEGIN
    DELETE FROM queued WHERE id=new.id;
    INSERT INTO queued SELECT id,size-local_bytes FROM pin_work WHERE id=new.id;
END;
CREATE TRIGGER queue_insert AFTER INSERT ON queued BEGIN UPDATE totals SET files=files+1,missing=missing+new.missing; END;
CREATE TRIGGER queue_delete AFTER DELETE ON queued BEGIN UPDATE totals SET files=files-1,missing=missing-old.missing; END;
CREATE TRIGGER queue_new_file AFTER INSERT ON nodes WHEN new.kind=2 AND new.visible AND new.covered BEGIN
    INSERT INTO refresh_work VALUES(new.id); END;
CREATE TRIGGER queue_changed_file AFTER UPDATE OF local_bytes,src,op,visible,covered,thumb,size ON nodes
WHEN new.kind=2 AND ((old.visible AND old.covered) OR (new.visible AND new.covered)) BEGIN
    INSERT INTO refresh_work VALUES(new.id); END;
CREATE TRIGGER queue_checked AFTER INSERT ON verified BEGIN
    INSERT INTO refresh_work SELECT id FROM nodes WHERE src=new.src AND op=new.op AND visible=1 AND covered=1; END;
CREATE TRIGGER queue_checked_thumb AFTER INSERT ON verified_thumbs BEGIN
    INSERT INTO refresh_work SELECT id FROM nodes WHERE src=new.src AND op=new.op AND visible=1 AND covered=1; END;
CREATE TRIGGER queue_local_thumb AFTER INSERT ON local BEGIN
    INSERT INTO refresh_work SELECT id FROM nodes WHERE thumb=new.blob AND visible=1 AND covered=1; END;
CREATE TRIGGER queue_missing_thumb AFTER DELETE ON local BEGIN
    INSERT INTO refresh_work SELECT id FROM nodes WHERE thumb=old.blob AND visible=1 AND covered=1; END;
