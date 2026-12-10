-- Frozen schema from the pre-optimization v4 index.
DROP TRIGGER files_ai;
         DROP TRIGGER files_ad;
         DROP TRIGGER files_au;
         DROP TABLE files_fts;
         DROP TABLE files;
         CREATE TABLE file_paths (
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE,
             parent TEXT NOT NULL,
             name TEXT NOT NULL
         );
         CREATE INDEX file_paths_parent ON file_paths(parent, name);
         CREATE TABLE file_entries (
             id INTEGER PRIMARY KEY,
             archive_id INTEGER NOT NULL REFERENCES archives(id) ON DELETE CASCADE,
             path_id INTEGER NOT NULL REFERENCES file_paths(id),
             type TEXT NOT NULL,
             size INTEGER NOT NULL,
             mtime TEXT,
             mode TEXT,
             uid INTEGER,
             gid INTEGER,
             user_name TEXT,
             group_name TEXT,
             link_target TEXT,
             health TEXT,
             UNIQUE(archive_id, path_id)
         );
         CREATE INDEX file_entries_path ON file_entries(path_id, archive_id);
         CREATE VIEW files AS
             SELECT f.id, f.archive_id, p.path, p.parent, p.name, f.type, f.size,
                    f.mtime, f.mode, f.uid, f.gid, f.user_name, f.group_name,
                    f.link_target, f.health, f.path_id
             FROM file_entries f JOIN file_paths p ON p.id = f.path_id;
         CREATE VIRTUAL TABLE files_fts USING fts5(
             path, content='file_paths', content_rowid='id', tokenize='trigram'
         );
         CREATE TRIGGER file_paths_ai AFTER INSERT ON file_paths BEGIN
             INSERT INTO files_fts(rowid,path) VALUES(new.id,new.path);
         END;
         CREATE TRIGGER file_paths_ad AFTER DELETE ON file_paths BEGIN
             INSERT INTO files_fts(files_fts,rowid,path) VALUES('delete',old.id,old.path);
         END;
         CREATE TRIGGER files_insert INSTEAD OF INSERT ON files BEGIN
             INSERT INTO file_paths(path,parent,name) VALUES(new.path,new.parent,new.name)
                 ON CONFLICT(path) DO NOTHING;
             INSERT INTO file_entries(archive_id,path_id,type,size,mtime,mode,uid,gid,
                                      user_name,group_name,link_target,health)
                 VALUES(new.archive_id,(SELECT id FROM file_paths WHERE path=new.path),
                        new.type,new.size,new.mtime,new.mode,new.uid,new.gid,
                        new.user_name,new.group_name,new.link_target,new.health);
         END;
         CREATE TRIGGER file_entries_ad AFTER DELETE ON file_entries BEGIN
             DELETE FROM file_paths WHERE id=old.path_id
                 AND NOT EXISTS(SELECT 1 FROM file_entries WHERE path_id=old.path_id);
         END;
PRAGMA user_version=4;
UPDATE index_meta SET schema_version=4;
