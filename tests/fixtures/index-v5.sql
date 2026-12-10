-- Frozen schema of the v5 index (applied after the v3 schema).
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
         CREATE TABLE file_versions (
             id INTEGER PRIMARY KEY,
             path_id INTEGER NOT NULL REFERENCES file_paths(id),
             type TEXT NOT NULL,
             size INTEGER NOT NULL,
             mtime TEXT, mode TEXT, uid INTEGER, gid INTEGER,
             user_name TEXT, group_name TEXT, link_target TEXT, health TEXT
         );
         CREATE UNIQUE INDEX file_versions_value ON file_versions(
             path_id,type,size,ifnull(mtime,0),ifnull(mode,0),
             ifnull(uid,''),ifnull(gid,''),ifnull(user_name,0),
             ifnull(group_name,0),ifnull(link_target,0),ifnull(health,0)
         );
         CREATE TABLE file_entries (
             id INTEGER PRIMARY KEY,
             archive_id INTEGER NOT NULL REFERENCES archives(id) ON DELETE CASCADE,
             path_id INTEGER NOT NULL REFERENCES file_paths(id),
             version_id INTEGER NOT NULL REFERENCES file_versions(id),
             UNIQUE(archive_id, path_id)
         );
         CREATE INDEX file_entries_path ON file_entries(path_id, archive_id);
         CREATE INDEX file_entries_version ON file_entries(version_id);
         CREATE VIEW files AS
             SELECT f.id, f.archive_id, p.path, p.parent, p.name, v.type, v.size,
                    v.mtime, v.mode, v.uid, v.gid, v.user_name, v.group_name,
                    v.link_target, v.health, f.path_id
             FROM file_entries f JOIN file_paths p ON p.id = f.path_id
             JOIN file_versions v ON v.id = f.version_id;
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
             INSERT INTO file_versions(path_id,type,size,mtime,mode,uid,gid,
                                       user_name,group_name,link_target,health)
                 VALUES((SELECT id FROM file_paths WHERE path=new.path),
                        new.type,new.size,new.mtime,new.mode,new.uid,new.gid,
                        new.user_name,new.group_name,new.link_target,new.health)
                 ON CONFLICT DO NOTHING;
             INSERT INTO file_entries(archive_id,path_id,version_id)
                 SELECT new.archive_id,v.path_id,v.id FROM file_versions v
                 WHERE v.path_id=(SELECT id FROM file_paths WHERE path=new.path)
                   AND v.type=new.type AND v.size=new.size
                   AND ifnull(v.mtime,0)=ifnull(new.mtime,0)
                   AND ifnull(v.mode,0)=ifnull(new.mode,0)
                   AND ifnull(v.uid,'')=ifnull(new.uid,'')
                   AND ifnull(v.gid,'')=ifnull(new.gid,'')
                   AND ifnull(v.user_name,0)=ifnull(new.user_name,0)
                   AND ifnull(v.group_name,0)=ifnull(new.group_name,0)
                   AND ifnull(v.link_target,0)=ifnull(new.link_target,0)
                   AND ifnull(v.health,0)=ifnull(new.health,0);
         END;
         CREATE TRIGGER file_entries_ad AFTER DELETE ON file_entries BEGIN
             DELETE FROM file_versions WHERE id=old.version_id
                 AND NOT EXISTS(SELECT 1 FROM file_entries WHERE version_id=old.version_id);
             DELETE FROM file_paths WHERE id=old.path_id
                 AND NOT EXISTS(SELECT 1 FROM file_entries WHERE path_id=old.path_id);
         END;
PRAGMA user_version=5;
UPDATE index_meta SET schema_version=5;
