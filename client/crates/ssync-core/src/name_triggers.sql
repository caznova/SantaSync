CREATE TRIGGER IF NOT EXISTS names_insert AFTER INSERT ON nodes BEGIN
    INSERT INTO names(rowid,folded) VALUES(new.rowid,new.folded);
END;
CREATE TRIGGER IF NOT EXISTS names_change AFTER UPDATE OF folded ON nodes WHEN new.folded!=old.folded BEGIN
    INSERT INTO names(names,rowid,folded) VALUES('delete',old.rowid,old.folded);
    INSERT INTO names(rowid,folded) VALUES(new.rowid,new.folded);
END;
