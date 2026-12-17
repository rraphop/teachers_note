-- 완료 이력이 남아 있는 할 일 번호도 다시 발급하지 않는다.
ALTER TABLE tasks RENAME TO tasks_v10;
DROP INDEX idx_tasks_due;
DROP INDEX idx_tasks_note;
CREATE TABLE tasks (
  id               INTEGER PRIMARY KEY AUTOINCREMENT,
  note_id          INTEGER REFERENCES notes(id) ON DELETE CASCADE,
  duty_id          INTEGER REFERENCES duties(id) ON DELETE SET NULL,
  title            TEXT NOT NULL,
  due_date         TEXT,
  due_time         TEXT,
  date_expr        TEXT,
  approximate      INTEGER NOT NULL DEFAULT 0,
  done             INTEGER NOT NULL DEFAULT 0,
  done_at          TEXT,
  source           TEXT NOT NULL CHECK (source IN ('ai','manual')),
  edited           INTEGER NOT NULL DEFAULT 0,
  remind_enabled   INTEGER NOT NULL DEFAULT 0,
  remind_offsets   TEXT NOT NULL DEFAULT '[]',
  remind_time      TEXT NOT NULL DEFAULT '08:30',
  remind_custom_at TEXT,
  created_at       TEXT NOT NULL,
  updated_at       TEXT NOT NULL
);
CREATE INDEX idx_tasks_due ON tasks(done, due_date);
CREATE INDEX idx_tasks_note ON tasks(note_id);
INSERT INTO tasks SELECT * FROM tasks_v10;
DROP TABLE tasks_v10;
INSERT INTO sqlite_sequence(name,seq) SELECT 'tasks',0 WHERE NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name='tasks');
UPDATE sqlite_sequence SET seq=max(seq,coalesce((SELECT max(from_task_id) FROM notes),0),
  coalesce((SELECT max(from_task_id) FROM duty_logs),0)) WHERE name='tasks';

-- 처리 도중 수정된 원문이나 교사가 저장한 분류에는 이전 AI 결과를 적용하지 않는다.
ALTER TABLE notes ADD COLUMN ai_ticket TEXT;
CREATE TABLE classification_reviews (
    note_id INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    plan_json TEXT NOT NULL
);
CREATE TRIGGER notes_invalidate_ai AFTER UPDATE OF raw_text ON notes BEGIN
    DELETE FROM classification_reviews WHERE note_id=NEW.id;
    UPDATE notes SET ai_ticket=NULL WHERE id=NEW.id;
END;
