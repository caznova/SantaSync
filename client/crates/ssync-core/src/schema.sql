-- Run once, when store.db is created. Cipher page size and connection settings are in lib.rs.
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS config(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), url TEXT NOT NULL, token TEXT NOT NULL,
    device TEXT NOT NULL, cursor INTEGER NOT NULL DEFAULT 0, pin_revision INTEGER NOT NULL DEFAULT 0,
    applied INTEGER NOT NULL DEFAULT 0, rejected INTEGER NOT NULL DEFAULT 0, changed INTEGER NOT NULL DEFAULT 0,
    last_sync_at_ms INTEGER
);
-- Only source frames needed to recover FileInfo keep their encrypted payload.
CREATE TABLE IF NOT EXISTS seen(seq INTEGER PRIMARY KEY, rid BLOB NOT NULL UNIQUE, payload BLOB);
CREATE TABLE IF NOT EXISTS counters(device BLOB PRIMARY KEY, highest BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS nodes(
    id BLOB NOT NULL UNIQUE, parent BLOB NOT NULL, name TEXT NOT NULL, display TEXT NOT NULL,
    folded TEXT NOT NULL, kind INTEGER NOT NULL CHECK(kind IN (1,2)), mtime INTEGER NOT NULL,
    seq INTEGER NOT NULL, created INTEGER NOT NULL, removed INTEGER NOT NULL, visible INTEGER NOT NULL,
    covered INTEGER NOT NULL, src INTEGER, op INTEGER,
    size INTEGER NOT NULL, mime TEXT NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL,
    duration INTEGER NOT NULL, taken INTEGER NOT NULL, thumb BLOB, local_bytes INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS siblings ON nodes(parent, name, created, id) WHERE removed=0;
CREATE INDEX IF NOT EXISTS children ON nodes(parent);
CREATE INDEX IF NOT EXISTS sources ON nodes(src,op) WHERE src IS NOT NULL;
-- Keep replay IDs forever. An encrypted frame need only stay while at least one node
-- (possibly removed, or a conflict copy) still needs a FileInfo in it.
CREATE TRIGGER IF NOT EXISTS discard_old_source AFTER UPDATE OF src ON nodes
    WHEN old.src IS NOT NULL AND old.src IS NOT new.src BEGIN
    UPDATE seen SET payload=NULL WHERE seq=old.src AND NOT EXISTS(SELECT 1 FROM nodes WHERE src=old.src);
END;
CREATE INDEX IF NOT EXISTS by_display ON nodes(parent,display) WHERE visible=1;
CREATE INDEX IF NOT EXISTS by_name ON nodes(parent,kind,name,display,id) WHERE visible=1;
CREATE INDEX IF NOT EXISTS by_mtime ON nodes(parent,kind,mtime,display,id) WHERE visible=1;
CREATE INDEX IF NOT EXISTS by_size ON nodes(parent,kind,size,display,id) WHERE visible=1;
CREATE INDEX IF NOT EXISTS by_taken ON nodes(parent,kind,taken,display,id) WHERE visible=1;
CREATE INDEX IF NOT EXISTS covered_files ON nodes(id) WHERE covered=1 AND visible=1 AND kind=2;
CREATE INDEX IF NOT EXISTS all_thumbs ON nodes(thumb) WHERE thumb IS NOT NULL;
CREATE INDEX IF NOT EXISTS covered_thumbs ON nodes(thumb) WHERE covered=1 AND thumb IS NOT NULL;
CREATE VIRTUAL TABLE IF NOT EXISTS names USING fts5(folded, content='nodes', tokenize='trigram case_sensitive 1', detail=none);
CREATE TABLE IF NOT EXISTS chunks(node BLOB NOT NULL, idx INTEGER NOT NULL, blob BLOB NOT NULL,
    plain_len INTEGER NOT NULL, PRIMARY KEY(node,idx)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS refs ON chunks(blob,node);
CREATE TABLE IF NOT EXISTS pins(id BLOB PRIMARY KEY,display TEXT NOT NULL DEFAULT '',visible INTEGER NOT NULL DEFAULT 1,
    files INTEGER NOT NULL DEFAULT 0,bytes INTEGER NOT NULL DEFAULT 0,full INTEGER NOT NULL DEFAULT 0,local INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS local(blob BLOB PRIMARY KEY, bytes INTEGER NOT NULL, thumb INTEGER NOT NULL,
    used INTEGER NOT NULL, protected INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS lru ON local(used);
-- Account logical plaintext bytes per file, but physical bytes once per blob. These
-- triggers run in the same transaction as all four ways a reference can become local/nonlocal.
CREATE TRIGGER IF NOT EXISTS chunk_added AFTER INSERT ON chunks WHEN new.blob IN (SELECT blob FROM local) BEGIN
    UPDATE nodes SET local_bytes=local_bytes+new.plain_len WHERE id=new.node;
END;
CREATE TRIGGER IF NOT EXISTS chunk_deleted AFTER DELETE ON chunks WHEN old.blob IN (SELECT blob FROM local) BEGIN
    UPDATE nodes SET local_bytes=local_bytes-old.plain_len WHERE id=old.node;
END;
CREATE TRIGGER IF NOT EXISTS blob_added AFTER INSERT ON local BEGIN
    UPDATE nodes SET local_bytes=local_bytes+r.bytes FROM
        (SELECT node,sum(plain_len) AS bytes FROM chunks WHERE blob=new.blob GROUP BY node) r WHERE nodes.id=r.node;
END;
CREATE TRIGGER IF NOT EXISTS blob_deleted AFTER DELETE ON local BEGIN
    UPDATE nodes SET local_bytes=local_bytes-r.bytes FROM
        (SELECT node,sum(plain_len) AS bytes FROM chunks WHERE blob=old.blob GROUP BY node) r WHERE nodes.id=r.node;
END;
-- Chunk zero is a single primary-key probe. Store gaps only in the tail so
-- the common one-chunk photo costs no second row during import or adoption.
CREATE TABLE missing_tail(node BLOB NOT NULL, idx INTEGER NOT NULL, PRIMARY KEY(node,idx)) WITHOUT ROWID;
CREATE TRIGGER tail_insert AFTER INSERT ON chunks WHEN new.idx>0 AND new.blob NOT IN (SELECT blob FROM local) BEGIN
    INSERT INTO missing_tail VALUES(new.node,new.idx); END;
CREATE TRIGGER tail_delete AFTER DELETE ON chunks WHEN old.idx>0 BEGIN
    DELETE FROM missing_tail WHERE node=old.node AND idx=old.idx; END;
CREATE INDEX tail_refs ON chunks(blob,node,idx) WHERE idx>0;
CREATE TRIGGER tail_local AFTER INSERT ON local BEGIN
    DELETE FROM missing_tail WHERE (node,idx) IN (SELECT node,idx FROM chunks WHERE blob=new.blob AND idx>0); END;
CREATE TRIGGER tail_missing AFTER DELETE ON local BEGIN
    INSERT INTO missing_tail SELECT node,idx FROM chunks WHERE blob=old.blob AND idx>0; END;
CREATE TABLE IF NOT EXISTS verified(src INTEGER NOT NULL, op INTEGER NOT NULL, PRIMARY KEY(src,op)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sync_folders(id TEXT PRIMARY KEY, local_path TEXT NOT NULL, remote_path TEXT NOT NULL,
    two_way INTEGER NOT NULL DEFAULT 1, interval_secs INTEGER NOT NULL DEFAULT 10, enabled INTEGER NOT NULL DEFAULT 1,
    last_sync_at_ms INTEGER, last_status TEXT, last_error TEXT);
CREATE TABLE IF NOT EXISTS verified_thumbs(src INTEGER NOT NULL, op INTEGER NOT NULL, PRIMARY KEY(src,op)) WITHOUT ROWID;
CREATE VIEW IF NOT EXISTS pin_work AS SELECT n.* FROM nodes n WHERE n.kind=2 AND n.covered=1 AND n.visible=1 AND (
    n.local_bytes<n.size OR NOT EXISTS(SELECT 1 FROM verified v WHERE v.src=n.src AND v.op=n.op) OR
    (n.thumb IS NOT NULL AND (n.thumb NOT IN (SELECT blob FROM local) OR NOT EXISTS(SELECT 1 FROM verified_thumbs v WHERE v.src=n.src AND v.op=n.op)))
);
PRAGMA application_id=0x73537931;
PRAGMA user_version=5;
COMMIT;
