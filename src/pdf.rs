use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;

use cairo::{Context, Format, ImageSurface, ImageSurfaceDataOwned};
use poppler::Document;

use crate::model::PAGE_WIDTH;

/// Largest bitmap side, in pixels; poppler slows down badly past this.
const MAX_PIXELS: f64 = 4096.0;

pub struct PdfDoc {
    document: Document,
    path: PathBuf,
    pub page_count: usize,
}

impl PdfDoc {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = gio::File::for_path(path);
        let document = Document::from_gfile(&file, None, None::<&gio::Cancellable>)
            .map_err(|e| format!("PDFを開けません: {e}"))?;
        let page_count = document.n_pages().max(0) as usize;
        Ok(Self {
            document,
            path: path.to_path_buf(),
            page_count,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn page_size_pt(&self, index: usize) -> Option<(f64, f64)> {
        self.document.page(index as i32).map(|page| page.size())
    }

    /// Draw a page into an existing context, scaled to the given point size.
    /// Used by the PDF export so the original page stays vector.
    pub fn render_into(&self, index: usize, ctx: &Context, width: f64, height: f64) -> bool {
        let Some(page) = self.document.page(index as i32) else {
            return false;
        };
        let (pw, ph) = page.size();
        if pw <= 0.0 || ph <= 0.0 || width <= 0.0 || height <= 0.0 {
            return false;
        }
        let _ = ctx.save();
        ctx.scale(width / pw, height / ph);
        page.render(ctx);
        let _ = ctx.restore();
        true
    }
}

fn render_to_data(
    document: &Document,
    index: usize,
    width_px: f64,
) -> Option<ImageSurfaceDataOwned> {
    let page = document.page(index as i32)?;
    let (pw, ph) = page.size();
    if pw <= 0.0 || ph <= 0.0 {
        return None;
    }
    let mut width = width_px.clamp(32.0, MAX_PIXELS);
    let mut height = width * ph / pw;
    if height > MAX_PIXELS {
        height = MAX_PIXELS;
        width = height * pw / ph;
    }
    let surface = ImageSurface::create(
        Format::ARgb32,
        (width.ceil() as i32).max(1),
        (height.ceil() as i32).max(1),
    )
    .ok()?;
    {
        let ctx = Context::new(&surface).ok()?;
        ctx.set_source_rgb(1.0, 1.0, 1.0);
        ctx.paint().ok()?;
        ctx.scale(width / pw, height / ph);
        page.render(&ctx);
    }
    surface.take_data().ok()
}

/// One page waiting to be rendered, and the zoom epoch it was asked for; a
/// result whose epoch no longer matches is stale and gets dropped.
pub struct RenderJob {
    pub path: PathBuf,
    pub index: usize,
    pub generation: u64,
    pub width_px: f64,
}

pub struct RenderDone {
    pub index: usize,
    pub generation: u64,
    /// `None` when the page could not be rendered.
    pub page: Option<ImageSurfaceDataOwned>,
}

struct Worker {
    queue: Sender<RenderJob>,
    done: Mutex<Receiver<RenderDone>>,
}

thread_local! {
    /// The document the render thread last opened, so scrubbing through pages
    /// does not re-parse the file for every page.
    static OPEN_DOCUMENT: RefCell<Option<(PathBuf, Document)>> = const { RefCell::new(None) };
}

fn with_document<R>(path: &Path, f: impl FnOnce(&Document) -> R) -> Option<R> {
    OPEN_DOCUMENT.with(|cell| {
        let mut slot = cell.borrow_mut();
        let stale = !matches!(&*slot, Some((cached, _)) if cached == path);
        if stale {
            let file = gio::File::for_path(path);
            let document = Document::from_gfile(&file, None, None::<&gio::Cancellable>).ok()?;
            *slot = Some((path.to_path_buf(), document));
        }
        slot.as_ref().map(|(_, document)| f(document))
    })
}

/// The render thread, started on first use. Rendering a page takes long enough
/// that doing it inside a frame makes panning a heavy PDF stutter.
fn worker() -> &'static Worker {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (queue, jobs) = channel::<RenderJob>();
        let (finish, done) = channel::<RenderDone>();
        let spawned = thread::Builder::new()
            .name("sumi-pdf".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
                    let page = with_document(&job.path, |document| {
                        render_to_data(document, job.index, job.width_px)
                    })
                    .flatten();
                    let finished = finish.send(RenderDone {
                        index: job.index,
                        generation: job.generation,
                        page,
                    });
                    if finished.is_err() {
                        break;
                    }
                }
            });
        if let Err(error) = spawned {
            eprintln!("[sumi:pdf] 描画スレッドを起動できません: {error}");
        }
        Worker {
            queue,
            done: Mutex::new(done),
        }
    })
}

/// Ask for a page to be rendered; the result appears in `next_rendered`.
pub fn request_render(job: RenderJob) {
    let _ = worker().queue.send(job);
}

/// The next finished page, if the render thread has one ready.
pub fn next_rendered() -> Option<RenderDone> {
    worker().done.lock().ok()?.try_recv().ok()
}

/// Read the page count and proportional world sizes (width = PAGE_WIDTH).
pub fn inspect(path: &Path) -> Result<(usize, Vec<[f64; 2]>), String> {
    let doc = PdfDoc::open(path)?;
    if doc.page_count == 0 {
        return Err("ページのないPDFです".into());
    }
    let mut sizes = Vec::with_capacity(doc.page_count);
    for index in 0..doc.page_count {
        let (w, h) = doc
            .page_size_pt(index)
            .ok_or_else(|| "PDFページを読み込めません".to_string())?;
        if w <= 0.0 || h <= 0.0 {
            sizes.push([PAGE_WIDTH, PAGE_WIDTH * 1.414]);
        } else {
            sizes.push([PAGE_WIDTH, PAGE_WIDTH * h / w]);
        }
    }
    Ok((doc.page_count, sizes))
}
