use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};

use crate::model::{Note, NoteKind, NoteMeta, Page, SavedView, ToolSettings};

pub struct Store {
    conn: Connection,
    pdf_dir: PathBuf,
    /// The database the save worker opens for itself.
    db_path: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self, String> {
        let data_dir = dirs::data_dir()
            .ok_or_else(|| "データディレクトリが見つかりません".to_string())?
            .join("sumi");
        Self::open_at(data_dir)
    }

    fn open_at(data_dir: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&data_dir)
            .map_err(|e| format!("データフォルダを作成できません: {e}"))?;
        let pdf_dir = data_dir.join("pdfs");
        fs::create_dir_all(&pdf_dir).map_err(|e| format!("PDFフォルダを作成できません: {e}"))?;

        let db_path = data_dir.join("sumi.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| format!("データベースを開けません: {e}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS notes (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                kind TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                page_count INTEGER NOT NULL,
                page_sizes TEXT NOT NULL,
                pages TEXT NOT NULL,
                pdf_file TEXT
             );
             CREATE TABLE IF NOT EXISTS note_pages (
                note_id TEXT NOT NULL,
                page_index INTEGER NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY (note_id, page_index)
             );
             CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
             );",
        )
        .map_err(|e| format!("データベースを初期化できません: {e}"))?;
        Ok(Self {
            conn,
            pdf_dir,
            db_path,
        })
    }

    /// Global tool settings shared by every note. Missing or broken values
    /// fall back to the built-in defaults.
    pub fn load_tool_settings(&self) -> ToolSettings {
        self.conn
            .query_row("SELECT value FROM settings WHERE key = 'tool'", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<ToolSettings>(&json).ok())
            .unwrap_or_default()
            .sanitized()
    }

    /// Where the note was left: camera and zoom, or `None` when it has never
    /// been closed.
    pub fn load_view(&self, note_id: &str) -> Option<SavedView> {
        let json = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [format!("view:{note_id}")],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()?;
        serde_json::from_str::<SavedView>(&json).ok()?.sanitized()
    }

    pub fn save_view(&self, note_id: &str, view: &SavedView) -> Result<(), String> {
        let json = serde_json::to_string(view).map_err(|e| e.to_string())?;
        self.conn
            .execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("view:{note_id}"), json],
            )
            .map_err(|e| format!("表示位置を保存できません: {e}"))?;
        Ok(())
    }

    pub fn delete_view(&self, note_id: &str) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM settings WHERE key = ?1",
                [format!("view:{note_id}")],
            )
            .map_err(|e| format!("表示位置を削除できません: {e}"))?;
        Ok(())
    }

    pub fn save_tool_settings(&self, settings: &ToolSettings) -> Result<(), String> {
        let json = serde_json::to_string(settings).map_err(|e| e.to_string())?;
        self.conn
            .execute(
                "INSERT INTO settings (key, value) VALUES ('tool', ?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![json],
            )
            .map_err(|e| format!("設定を保存できません: {e}"))?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<NoteMeta>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, title, kind, created_at, updated_at, page_count
                 FROM notes ORDER BY updated_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(NoteMeta {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    kind: NoteKind::from_str(&row.get::<_, String>(2)?),
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                    page_count: row.get::<_, i64>(5)? as usize,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub fn load(&self, id: &str) -> Result<Note, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, title, kind, created_at, updated_at, page_sizes, pages, pdf_file
                 FROM notes WHERE id = ?1",
            )
            .map_err(|e| e.to_string())?;
        let (id, title, kind, created_at, updated_at, sizes_json, legacy_pages, pdf_file) = stmt
            .query_row(params![id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "ノートが見つかりません".to_string())?;

        let page_sizes: Vec<[f64; 2]> = serde_json::from_str(&sizes_json).unwrap_or_default();
        let mut pages = self.load_page_rows(&id)?;
        if pages.is_empty() {
            // Notes written by older releases keep all pages in notes.pages.
            // Move them into note_pages once, lazily.
            let legacy: Vec<Page> = serde_json::from_str(&legacy_pages).unwrap_or_default();
            if !legacy.is_empty() {
                self.save_all_pages(&id, &legacy)?;
                self.conn
                    .execute("UPDATE notes SET pages='[]' WHERE id = ?1", params![id])
                    .map_err(|e| e.to_string())?;
                pages = legacy;
            }
        }
        while pages.len() < page_sizes.len() {
            pages.push(Page::default());
        }

        Ok(Note {
            id,
            title,
            kind: NoteKind::from_str(&kind),
            created_at,
            updated_at,
            page_sizes,
            pages,
            pdf_file,
        })
    }

    fn load_page_rows(&self, id: &str) -> Result<Vec<Page>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT page_index, data FROM note_pages
                 WHERE note_id = ?1 ORDER BY page_index",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![id], |row| {
                Ok((row.get::<_, i64>(0)? as usize, row.get::<_, String>(1)?))
            })
            .map_err(|e| e.to_string())?;

        let mut pages = BTreeMap::<usize, Page>::new();
        for row in rows {
            let (index, data) = row.map_err(|e| e.to_string())?;
            if let Ok(page) = serde_json::from_str::<Page>(&data) {
                pages.insert(index, page);
            }
        }
        let count = pages.keys().next_back().map(|index| index + 1).unwrap_or(0);
        let mut result = Vec::with_capacity(count);
        for index in 0..count {
            result.push(pages.remove(&index).unwrap_or_default());
        }
        Ok(result)
    }

    /// Save note metadata and only the pages whose index is in `dirty_pages`.
    pub fn save(&self, note: &Note, dirty_pages: &[usize]) -> Result<(), String> {
        let job = SaveJob::from_note(0, note, dirty_pages);
        write_job(&self.conn, &job)
    }

    /// Start a save thread with its own database connection. The caller only
    /// hands over cloned pages; the JSON encoding and the SQLite transaction
    /// happen on that thread.
    pub fn spawn_save_worker(&self) -> Result<SaveWorker, String> {
        SaveWorker::spawn(self.db_path.clone())
    }

    pub fn save_all(&self, note: &Note) -> Result<(), String> {
        let pages: Vec<usize> = (0..note.pages.len()).collect();
        self.save(note, &pages)
    }

    fn save_all_pages(&self, id: &str, pages: &[Page]) -> Result<(), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("保存を開始できません: {e}"))?;
        for (index, page) in pages.iter().enumerate() {
            let data = serde_json::to_string(page).map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO note_pages (note_id, page_index, data)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(note_id, page_index) DO UPDATE SET data=excluded.data",
                params![id, index as i64, data],
            )
            .map_err(|e| format!("ページを保存できません: {e}"))?;
        }
        tx.execute(
            "DELETE FROM note_pages WHERE note_id = ?1 AND page_index >= ?2",
            params![id, pages.len() as i64],
        )
        .map_err(|e| format!("古いページを削除できません: {e}"))?;
        tx.commit()
            .map_err(|e| format!("保存を確定できません: {e}"))?;
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let pdf: Option<String> = self
            .conn
            .query_row(
                "SELECT pdf_file FROM notes WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .flatten();
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM note_pages WHERE note_id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM notes WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        if let Some(name) = pdf {
            let _ = fs::remove_file(self.pdf_dir.join(name));
        }
        Ok(())
    }

    /// Copy an imported PDF into the data directory and return its file name.
    pub fn import_pdf(&self, id: &str, source: &Path) -> Result<String, String> {
        let name = format!("{id}.pdf");
        fs::copy(source, self.pdf_dir.join(&name))
            .map_err(|e| format!("PDFをコピーできません: {e}"))?;
        Ok(name)
    }

    pub fn pdf_path(&self, name: &str) -> PathBuf {
        self.pdf_dir.join(name)
    }
}

/// One note written by the background worker. It is built on the main thread,
/// which only clones the note metadata and the pages that changed; the JSON
/// encoding and the SQLite transaction happen on the worker thread.
pub struct SaveJob {
    /// Sequence number from the worker, so a caller can tell when everything it
    /// queued has reached the database.
    pub generation: u64,
    pub id: String,
    pub title: String,
    pub kind: NoteKind,
    pub created_at: i64,
    pub updated_at: i64,
    pub page_sizes: Vec<[f64; 2]>,
    pub pdf_file: Option<String>,
    pub page_count: usize,
    pub dirty_pages: Vec<(usize, Page)>,
}

impl SaveJob {
    fn from_note(generation: u64, note: &Note, dirty_pages: &[usize]) -> Self {
        Self {
            generation,
            id: note.id.clone(),
            title: note.title.clone(),
            kind: note.kind,
            created_at: note.created_at,
            updated_at: note.updated_at,
            page_sizes: note.page_sizes.clone(),
            pdf_file: note.pdf_file.clone(),
            page_count: note.pages.len(),
            dirty_pages: dirty_pages
                .iter()
                .filter_map(|&index| note.pages.get(index).map(|page| (index, page.clone())))
                .collect(),
        }
    }
}

enum SaveTask {
    Job(SaveJob),
    Stop,
}

/// Called on the worker thread when a write fails, so the UI can put the note
/// back into the pending set.
type ErrorHandler = Box<dyn Fn(&str, &str) + Send>;

/// What the worker has finished so far, shared with the thread that waits.
struct Progress {
    finished: Mutex<u64>,
    signal: Condvar,
}

/// A single background thread that owns its own database connection and writes
/// saves off the UI thread, so a 7.8 MB page JSON never stalls a frame.
pub struct SaveWorker {
    tx: Option<Sender<SaveTask>>,
    progress: Arc<Progress>,
    handler: Arc<Mutex<Option<ErrorHandler>>>,
    /// Highest generation handed to the worker so far.
    submitted: Cell<u64>,
    handle: Option<JoinHandle<()>>,
}

impl SaveWorker {
    fn spawn(db_path: PathBuf) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<SaveTask>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let progress = Arc::new(Progress {
            finished: Mutex::new(0),
            signal: Condvar::new(),
        });
        let handler: Arc<Mutex<Option<ErrorHandler>>> = Arc::new(Mutex::new(None));

        let thread_progress = Arc::clone(&progress);
        let thread_handler = Arc::clone(&handler);
        let handle = thread::Builder::new()
            .name("sumi-save".to_string())
            .spawn(move || {
                let conn = match open_connection(&db_path) {
                    Ok(conn) => conn,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }
                for task in rx {
                    match task {
                        SaveTask::Job(job) => {
                            let generation = job.generation;
                            let id = job.id.clone();
                            if let Err(error) = write_job(&conn, &job) {
                                if let Ok(guard) = thread_handler.lock() {
                                    if let Some(report) = guard.as_ref() {
                                        report(&id, &error);
                                    }
                                }
                            }
                            // Mark the job done before reporting, so a failure
                            // callback can never hold up a waiting flush.
                            finish_job(&thread_progress, generation);
                        }
                        SaveTask::Stop => break,
                    }
                }
                // Nothing else will be written, so release any waiter.
                finish_job(&thread_progress, u64::MAX);
            })
            .map_err(|e| format!("保存ワーカーを起動できません: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
                progress,
                handler,
                submitted: Cell::new(0),
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                Err("保存ワーカーを起動できません".to_string())
            }
        }
    }

    /// Install the callback that reports failed writes. It runs on the worker
    /// thread, so it must not touch the UI directly.
    pub fn set_error_handler(&self, report: ErrorHandler) {
        if let Ok(mut guard) = self.handler.lock() {
            *guard = Some(report);
        }
    }

    /// Queue a save for `note`, cloning only its metadata and the pages whose
    /// index is in `dirty_pages`. Nothing is serialised or written here, so the
    /// call returns without blocking the UI thread.
    pub fn submit_note(&self, note: &Note, dirty_pages: &[usize]) -> Result<(), String> {
        let generation = self.submitted.get() + 1;
        let job = SaveJob::from_note(generation, note, dirty_pages);
        let Some(tx) = self.tx.as_ref() else {
            return Err("保存ワーカーが停止しています".to_string());
        };
        tx.send(SaveTask::Job(job))
            .map_err(|_| "保存ワーカーが停止しています".to_string())?;
        self.submitted.set(generation);
        Ok(())
    }

    /// Whether every job handed over so far has reached the database.
    pub fn is_flushed(&self) -> bool {
        let target = self.submitted.get();
        match self.progress.finished.lock() {
            Ok(finished) => *finished >= target,
            Err(_) => true,
        }
    }

    /// Block until every queued job has been written (or the worker died).
    pub fn flush_and_wait(&self) {
        let target = self.submitted.get();
        let Ok(mut finished) = self.progress.finished.lock() else {
            return;
        };
        while *finished < target {
            let Ok((guard, _)) = self
                .progress
                .signal
                .wait_timeout(finished, Duration::from_millis(20))
            else {
                return;
            };
            finished = guard;
            let worker_gone = self
                .handle
                .as_ref()
                .map(|handle| handle.is_finished())
                .unwrap_or(true);
            if *finished < target && worker_gone {
                break;
            }
        }
    }

    /// Generation of the last queued job; only useful to tests.
    #[allow(dead_code)]
    pub fn last_generation(&self) -> u64 {
        self.submitted.get()
    }
}

impl Drop for SaveWorker {
    fn drop(&mut self) {
        // Jobs already queued are written before the stop request is read, so
        // nothing is lost when the window goes away.
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SaveTask::Stop);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn finish_job(progress: &Progress, generation: u64) {
    if let Ok(mut finished) = progress.finished.lock() {
        if *finished < generation {
            *finished = generation;
        }
    }
    progress.signal.notify_all();
}

fn open_connection(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("データベースを開けません: {e}"))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .map_err(|e| format!("データベースを初期化できません: {e}"))?;
    Ok(conn)
}

/// Write one job: the metadata row, the changed pages, and the cleanup of pages
/// past the end. All of the encoding happens here, on the worker thread.
fn write_job(conn: &Connection, job: &SaveJob) -> Result<(), String> {
    let sizes = serde_json::to_string(&job.page_sizes).map_err(|e| e.to_string())?;
    let mut encoded: Vec<(usize, String)> = Vec::with_capacity(job.dirty_pages.len());
    for (index, page) in &job.dirty_pages {
        let data = serde_json::to_string(page).map_err(|e| e.to_string())?;
        encoded.push((*index, data));
    }

    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("保存を開始できません: {e}"))?;
    tx.execute(
        "INSERT INTO notes
            (id, title, kind, created_at, updated_at, page_count, page_sizes, pages, pdf_file)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '[]', ?8)
         ON CONFLICT(id) DO UPDATE SET
            title=excluded.title, kind=excluded.kind, updated_at=excluded.updated_at,
            page_count=excluded.page_count, page_sizes=excluded.page_sizes,
            pages='[]', pdf_file=excluded.pdf_file",
        params![
            job.id,
            job.title,
            job.kind.as_str(),
            job.created_at,
            job.updated_at,
            job.page_count as i64,
            sizes,
            job.pdf_file,
        ],
    )
    .map_err(|e| format!("保存できません: {e}"))?;

    for (index, data) in encoded {
        tx.execute(
            "INSERT INTO note_pages (note_id, page_index, data)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(note_id, page_index) DO UPDATE SET data=excluded.data",
            params![job.id, index as i64, data],
        )
        .map_err(|e| format!("ページを保存できません: {e}"))?;
    }
    tx.execute(
        "DELETE FROM note_pages WHERE note_id = ?1 AND page_index >= ?2",
        params![job.id, job.page_count as i64],
    )
    .map_err(|e| format!("古いページを削除できません: {e}"))?;
    tx.commit()
        .map_err(|e| format!("保存を確定できません: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        PenPreset, Point, SavedView, ShapeKind, Stroke, StrokeTool, Tool, HIGHLIGHTER_SIZE_RANGE,
        PEN_SIZE_RANGE,
    };

    fn temp_store() -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sumi-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open_at(dir.clone()).unwrap();
        (store, dir)
    }

    fn test_note() -> Note {
        let mut note = Note::new(NoteKind::Paged, "test");
        note.pages[0].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 3.0,
            points: vec![
                Point {
                    x: 10.0,
                    y: 10.0,
                    p: 0.5,
                },
                Point {
                    x: 20.0,
                    y: 20.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        note.add_page();
        note
    }

    #[test]
    fn saves_and_loads_pages() {
        let (store, dir) = temp_store();
        let note = test_note();
        store.save_all(&note).unwrap();
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages, note.pages);
        assert_eq!(loaded.title, note.title);

        let mut changed = note.clone();
        changed.pages[1].pattern = crate::model::PaperPattern::Grid;
        changed.pages[1].strokes.push(Stroke {
            id: 2,
            tool: StrokeTool::Pen,
            color: "#ff0000".into(),
            width: 3.0,
            points: vec![Point {
                x: 1.0,
                y: 2.0,
                p: 0.5,
            }],
            shape: None,
            filled: false,
        });
        store.save(&changed, &[1]).unwrap();
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages, changed.pages);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn remembers_where_each_note_was_left() {
        let (store, dir) = temp_store();
        let note = test_note();
        store.save_all(&note).unwrap();
        assert_eq!(store.load_view(&note.id), None);

        let view = SavedView {
            tx: -120.5,
            ty: 48.25,
            zoom: 1.75,
        };
        store.save_view(&note.id, &view).unwrap();
        assert_eq!(store.load_view(&note.id), Some(view));

        // Another note keeps its own spot.
        assert_eq!(store.load_view("other-note"), None);

        // A nonsensical view is ignored instead of dropping the user into it.
        store
            .conn
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = ?2",
                params![
                    "{\"tx\":0.0,\"ty\":0.0,\"zoom\":900.0}",
                    format!("view:{}", note.id)
                ],
            )
            .unwrap();
        assert_eq!(store.load_view(&note.id), None);

        store.save_view(&note.id, &view).unwrap();
        store.delete_view(&note.id).unwrap();
        assert_eq!(store.load_view(&note.id), None);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stores_tool_settings_globally() {
        let (store, dir) = temp_store();
        assert_eq!(store.load_tool_settings(), ToolSettings::default());

        let settings = ToolSettings {
            pen_size: 7.5,
            highlighter_size: 30.0,
            eraser_size: 40.0,
            tool: Tool::Highlighter,
            pen_color: "#2e9e6b".to_string(),
            highlight_color: "#9bd7ff".to_string(),
            shape_kind: ShapeKind::Ellipse,
            shape_filled: true,
            eraser_marker_only: true,
            touch_pan: true,
            presets: vec![
                PenPreset {
                    color: "#1f2933".to_string(),
                    width: 2.5,
                },
                PenPreset {
                    color: "#e5484d".to_string(),
                    width: 6.0,
                },
                PenPreset {
                    color: "#2f6fed".to_string(),
                    width: 4.5,
                },
            ],
        };
        store.save_tool_settings(&settings).unwrap();
        assert_eq!(store.load_tool_settings(), settings);

        // Later notes and pages see the same values.
        let note = test_note();
        store.save_all(&note).unwrap();
        assert_eq!(store.load_tool_settings(), settings);

        // Out-of-range values are clamped on load.
        store
            .conn
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = 'tool'",
                params!["{\"pen_size\":100.0,\"highlighter_size\":-4.0,\"eraser_size\":26.0}"],
            )
            .unwrap();
        let loaded = store.load_tool_settings();
        assert_eq!(loaded.pen_size, PEN_SIZE_RANGE.1);
        assert_eq!(loaded.highlighter_size, HIGHLIGHTER_SIZE_RANGE.0);
        assert_eq!(loaded.eraser_size, 26.0);
        // Tool, colours and presets survive a round trip and are repaired when
        // they make no sense.
        assert_eq!(loaded.tool, Tool::Pen);
        assert_eq!(loaded.pen_color, ToolSettings::default().pen_color);
        assert_eq!(loaded.presets.len(), crate::model::PRESET_SLOTS);

        store
            .conn
            .execute(
                "UPDATE settings SET value = ?1 WHERE key = 'tool'",
                params![
                    "{\"pen_color\":\"not a colour\",\"highlight_color\":\"#12345\",\"presets\":[{\"color\":\"#abc\",\"width\":-5.0}],\"tool\":\"shape\"}"
                ],
            )
            .unwrap();
        let loaded = store.load_tool_settings();
        assert_eq!(loaded.tool, Tool::Shape);
        assert_eq!(loaded.pen_color, ToolSettings::default().pen_color);
        assert_eq!(loaded.presets[0].width, PEN_SIZE_RANGE.0);
        assert_eq!(loaded.presets.len(), crate::model::PRESET_SLOTS);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn keeps_shape_strokes_and_reads_old_pages() {
        let (store, dir) = temp_store();
        let mut note = Note::new(NoteKind::Paged, "shapes");
        note.pages[0].strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 2.0,
            points: vec![
                Point {
                    x: 1.0,
                    y: 1.0,
                    p: 0.5,
                },
                Point {
                    x: 9.0,
                    y: 5.0,
                    p: 0.5,
                },
            ],
            shape: Some(ShapeKind::Rect),
            filled: false,
        });
        store.save_all(&note).unwrap();
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages[0].strokes[0].shape, Some(ShapeKind::Rect));

        // Pages written before shapes existed have no `shape` field.
        store
            .conn
            .execute(
                "UPDATE note_pages SET data = ?1 WHERE note_id = ?2 AND page_index = 0",
                params![
                    "{\"strokes\":[{\"id\":1,\"tool\":\"pen\",\"color\":\"#000000\",\"width\":3.0,\"points\":[{\"x\":1.0,\"y\":2.0}]}]}",
                    note.id
                ],
            )
            .unwrap();
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages[0].strokes[0].shape, None);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn migrates_legacy_pages_column() {
        let (store, dir) = temp_store();
        let note = test_note();
        let pages = serde_json::to_string(&note.pages).unwrap();
        let sizes = serde_json::to_string(&note.page_sizes).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO notes (id, title, kind, created_at, updated_at, page_count,
                                    page_sizes, pages, pdf_file)
                 VALUES (?1, ?2, 'paged', 0, 0, 2, ?3, ?4, NULL)",
                params![note.id, note.title, sizes, pages],
            )
            .unwrap();
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages, note.pages);
        let loaded_again = store.load(&note.id).unwrap();
        assert_eq!(loaded_again.pages, note.pages);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    /// A page with one stroke at `x`, so two versions of a note differ visibly.
    fn page_with_stroke(x: f64) -> Page {
        let mut page = Page::default();
        page.strokes.push(Stroke {
            id: 1,
            tool: StrokeTool::Pen,
            color: "#000000".into(),
            width: 3.0,
            points: vec![
                Point { x, y: 0.0, p: 0.5 },
                Point {
                    x: x + 10.0,
                    y: 10.0,
                    p: 0.5,
                },
            ],
            shape: None,
            filled: false,
        });
        page
    }

    #[test]
    fn save_worker_writes_in_generation_order() {
        let (store, dir) = temp_store();
        let worker = store.spawn_save_worker().unwrap();

        let mut note = test_note();
        note.pages[0] = page_with_stroke(1.0);
        worker.submit_note(&note, &[0]).unwrap();
        assert_eq!(worker.last_generation(), 1);

        // A second change to the same page lands after the first one.
        note.pages[0] = page_with_stroke(50.0);
        note.updated_at += 1;
        worker.submit_note(&note, &[0]).unwrap();
        assert_eq!(worker.last_generation(), 2);

        worker.flush_and_wait();
        assert!(worker.is_flushed());

        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages[0], note.pages[0]);
        assert_eq!(loaded.updated_at, note.updated_at);
        assert_eq!(loaded.pages.len(), note.pages.len());

        drop(worker);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_worker_writes_only_the_dirty_pages() {
        let (store, dir) = temp_store();
        let mut note = test_note();
        note.pages[0] = page_with_stroke(1.0);
        note.pages[1] = page_with_stroke(2.0);
        store.save_all(&note).unwrap();

        let worker = store.spawn_save_worker().unwrap();
        // Both pages change in memory, but only page 0 is handed over.
        note.pages[0] = page_with_stroke(30.0);
        note.pages[1] = page_with_stroke(70.0);
        worker.submit_note(&note, &[0]).unwrap();
        worker.flush_and_wait();

        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages[0].strokes[0].points[0].x, 30.0);
        // The page that was not dirty keeps what is on disk.
        assert_eq!(loaded.pages[1].strokes[0].points[0].x, 2.0);

        drop(worker);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_worker_drains_on_flush_and_on_drop() {
        let (store, dir) = temp_store();
        let mut note = test_note();
        note.pages[0] = page_with_stroke(3.0);
        note.pages[1] = page_with_stroke(4.0);

        let worker = store.spawn_save_worker().unwrap();
        for (index, x) in [(0usize, 11.0), (1usize, 12.0)] {
            note.pages[index] = page_with_stroke(x);
            worker.submit_note(&note, &[index]).unwrap();
        }
        // Two jobs are queued; the flush waits for both.
        worker.flush_and_wait();
        assert!(worker.is_flushed());
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages[0].strokes[0].points[0].x, 11.0);
        assert_eq!(loaded.pages[1].strokes[0].points[0].x, 12.0);

        // A job still in flight when the worker goes away is not lost.
        note.pages[0] = page_with_stroke(99.0);
        worker.submit_note(&note, &[0]).unwrap();
        drop(worker);
        let loaded = store.load(&note.id).unwrap();
        assert_eq!(loaded.pages[0].strokes[0].points[0].x, 99.0);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_worker_reports_a_failed_write() {
        let (store, dir) = temp_store();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = store.spawn_save_worker().unwrap();
        worker.set_error_handler(Box::new(move |note_id, error| {
            let _ = tx.send((note_id.to_string(), error.to_string()));
        }));

        // Without the page table the worker's transaction cannot land, so the
        // failure has to come back through the handler.
        store
            .conn
            .execute_batch("DROP TABLE note_pages")
            .unwrap();

        let note = test_note();
        worker.submit_note(&note, &[0]).unwrap();
        worker.flush_and_wait();
        let reported = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(reported.0, note.id);
        assert!(!reported.1.is_empty());

        drop(worker);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }
}
