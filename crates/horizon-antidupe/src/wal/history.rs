use super::{Limits, RecordKind, WAL_FILE, atomic_write, invalid, scan, sync_dir};
use horizon_core::provenance::Report;
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::SystemTime,
};

pub(super) fn archive(dir: &Path, generation: u64) -> io::Result<()> {
    let history = dir.join("history");
    fs::create_dir_all(&history)?;
    sync_dir(dir)?;
    match fs::hard_link(
        dir.join(WAL_FILE),
        history.join(format!("{generation}.wal")),
    ) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    sync_dir(&history)
}

#[derive(Clone)]
struct Segment {
    generation: u64,
    bytes: u64,
    age: std::time::Duration,
}

#[derive(Clone)]
pub(super) struct Catalogue {
    path: Arc<Path>,
    segments: Arc<Mutex<Vec<Segment>>>,
    pending: Arc<(Mutex<usize>, Condvar)>,
    readers: Arc<Mutex<()>>,
}

impl Catalogue {
    fn path(&self, generation: u64, ext: &str) -> PathBuf {
        self.path.join(format!("{generation}.{ext}"))
    }

    fn list(&self) -> io::Result<Vec<Segment>> {
        let entries = match fs::read_dir(&self.path) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut segments = Vec::new();
        for entry in entries {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(generation) = filename
                .to_str()
                .and_then(|name| name.strip_suffix(".wal"))
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            let meta = entry.metadata()?;
            let bytes = meta.len()
                + fs::metadata(self.path(generation, "idx")).map_or(0, |meta| meta.len());
            let age = SystemTime::now()
                .duration_since(meta.modified()?)
                .unwrap_or_default();
            segments.push(Segment {
                generation,
                bytes,
                age,
            });
        }
        segments.sort_unstable_by_key(|segment| segment.generation);
        Ok(segments)
    }

    fn refresh(&self, limits: Limits) -> io::Result<()> {
        let mut segments = self.list()?;
        let mut total: u64 = segments.iter().map(|segment| segment.bytes).sum();
        segments.retain(|segment| {
            if total <= limits.history && segment.age <= limits.age {
                return true;
            }
            let _readers = self.readers.lock().unwrap();
            match fs::remove_file(self.path(segment.generation, "wal")) {
                Ok(()) => {
                    if let Err(err) = fs::remove_file(self.path(segment.generation, "idx"))
                        && err.kind() != io::ErrorKind::NotFound
                    {
                        log::error!(
                            "prune anti-dupe history index {}: {err}",
                            segment.generation
                        );
                    }
                    total -= segment.bytes;
                    false
                }
                Err(err) => {
                    log::error!(
                        "prune anti-dupe history segment {}: {err}",
                        segment.generation
                    );
                    true
                }
            }
        });
        let mut added_index_bytes = false;
        for segment in &segments {
            if !self.path(segment.generation, "idx").try_exists()? {
                let mut ids = BTreeSet::new();
                scan(
                    &mut File::open(self.path(segment.generation, "wal"))?,
                    None,
                    |_, record| {
                        record.ids(|id| {
                            ids.insert(id);
                        });
                    },
                )?;
                let bytes: Vec<_> = ids
                    .into_iter()
                    .filter(|id| *id != 0)
                    .flat_map(u64::to_le_bytes)
                    .collect();
                atomic_write(&self.path, &format!("{}.idx", segment.generation), &bytes)?;
                added_index_bytes |= !bytes.is_empty();
            }
        }
        if added_index_bytes {
            return self.refresh(limits);
        }
        if self.path.is_dir() {
            for entry in fs::read_dir(&self.path)? {
                let entry = entry?;
                let filename = entry.file_name();
                if let Some(generation) = filename
                    .to_str()
                    .and_then(|name| {
                        name.strip_suffix(".idx")
                            .or_else(|| name.strip_suffix(".idx.tmp"))
                    })
                    .and_then(|name| name.parse::<u64>().ok())
                    && !self.path(generation, "wal").try_exists()?
                {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        *self.segments.lock().unwrap() = segments;
        Ok(())
    }

    fn lookup(
        &self,
        segments: &[Segment],
        id: u64,
        lines: &mut Vec<String>,
        children: &mut BTreeSet<u64>,
    ) -> Option<u64> {
        let mut parent = None;
        for segment in segments {
            let generation = segment.generation;
            let result = (|| {
                let mut wal = {
                    let _reader = self.readers.lock().unwrap();
                    let mut index = File::open(self.path(generation, "idx"))?;
                    if !index_has(&mut index, id)? {
                        return Ok(());
                    }
                    File::open(self.path(generation, "wal"))?
                };
                scan(&mut wal, None, |batch, record| {
                    if let RecordKind::Mint {
                        id: child, entry, ..
                    }
                    | RecordKind::Split {
                        id: child, entry, ..
                    }
                    | RecordKind::Move { id: child, entry } = &record
                    {
                        if entry.parent == id {
                            children.insert(*child);
                        }
                        if *child == id && entry.parent != 0 {
                            parent = Some(entry.parent);
                        }
                    }
                    if let Some(detail) = record.describe(id) {
                        lines.push(format!(
                            "history {generation} #{id:#018x} tick {} actor {:?} cause {:?} mint {:?}: {detail}",
                            batch.tick, batch.actor, batch.cause, batch.mint,
                        ));
                    }
                })?;
                Ok::<_, io::Error>(())
            })();
            if let Err(err) = result {
                lines.push(format!("history {generation} unavailable: {err}"));
            }
        }
        parent
    }
}

fn index_has(file: &mut File, id: u64) -> io::Result<bool> {
    let bytes = file.metadata()?.len();
    if !bytes.is_multiple_of(8) {
        return Err(invalid("invalid anti-dupe history index length"));
    }
    let (mut low, mut high) = (0, bytes / 8);
    while low < high {
        let mid = low + (high - low) / 2;
        file.seek(SeekFrom::Start(mid * 8))?;
        let mut word = [0; 8];
        file.read_exact(&mut word)?;
        match u64::from_le_bytes(word).cmp(&id) {
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Less => low = mid + 1,
            std::cmp::Ordering::Greater => high = mid,
        }
    }
    Ok(false)
}

struct Trace {
    ticket: u64,
    id: u64,
    parents: Vec<(u64, u64)>,
    children: BTreeSet<u64>,
}

type Reports = Vec<(u64, Report)>;

#[derive(Clone)]
pub(crate) struct History {
    catalogue: Catalogue,
    request: mpsc::SyncSender<Trace>,
    completed: Arc<Mutex<Reports>>,
}

impl History {
    pub(super) fn start(path: PathBuf) -> io::Result<Self> {
        let catalogue = Catalogue {
            path: path.into(),
            segments: Arc::default(),
            pending: Arc::default(),
            readers: Arc::default(),
        };
        // Include recoverable segments in status even if the writer is rebuilding indexes.
        *catalogue.segments.lock().unwrap() = catalogue.list()?;
        let (request, requests) = mpsc::sync_channel::<Trace>(16);
        let completed = Arc::new(Mutex::new(Vec::new()));
        let worker_catalogue = catalogue.clone();
        let worker_completed = completed.clone();
        thread::Builder::new()
            .name("horizon-antidupe-trace".into())
            .spawn(move || {
                while let Ok(mut trace) = requests.recv() {
                    let (pending, ready) = &*worker_catalogue.pending;
                    let guard = pending.lock().unwrap();
                    drop(ready.wait_while(guard, |pending| *pending != 0).unwrap());
                    let segments = worker_catalogue.segments.lock().unwrap().clone();
                    let mut lines = Vec::new();
                    let mut seen = HashSet::new();
                    let mut id = trace.id;
                    for _ in 0..=16 {
                        if !seen.insert(id) {
                            lines.push(format!("parent cycle at {id:#018x}"));
                            break;
                        }
                        let mut children = BTreeSet::new();
                        let archived_parent =
                            worker_catalogue.lookup(&segments, id, &mut lines, &mut children);
                        if id == trace.id {
                            trace.children.append(&mut children);
                        }
                        let Some(parent) = trace
                            .parents
                            .iter()
                            .find(|&&(child, _)| child == id)
                            .map(|&(_, parent)| parent)
                            .or(archived_parent)
                        else {
                            break;
                        };
                        lines.push(format!("{id:#018x} parent {parent:#018x}"));
                        id = parent;
                    }
                    if !trace.children.is_empty() {
                        lines.push(format!(
                            "children: {}",
                            trace
                                .children
                                .into_iter()
                                .map(|id| format!("{id:#018x}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    if lines.is_empty() {
                        lines.push("No matching events in retained history.".into());
                    }
                    worker_completed
                        .lock()
                        .unwrap()
                        .push((trace.ticket, Report { lines, done: true }));
                }
            })?;
        Ok(Self {
            catalogue,
            request,
            completed,
        })
    }

    pub(super) fn index_writer(&self, limits: Limits) -> io::Result<IndexWriter> {
        let catalogue = self.catalogue.clone();
        let (send, receive) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name("horizon-antidupe-index".into())
            .spawn(move || {
                while receive.recv().is_ok() {
                    if let Err(err) = catalogue.refresh(limits) {
                        log::error!("maintain anti-dupe WAL history: {err}");
                    }
                    let (pending, ready) = &*catalogue.pending;
                    *pending.lock().unwrap() -= 1;
                    ready.notify_all();
                }
            })?;
        let writer = IndexWriter {
            send: Some(send),
            join: Some(join),
            catalogue: self.catalogue.clone(),
        };
        writer.refresh();
        Ok(writer)
    }

    pub(crate) fn stats(&self) -> (usize, u64) {
        let segments = self.catalogue.segments.lock().unwrap();
        (
            segments.len(),
            segments.iter().map(|segment| segment.bytes).sum(),
        )
    }

    pub(crate) fn trace(
        &self,
        ticket: u64,
        id: u64,
        parents: Vec<(u64, u64)>,
        children: BTreeSet<u64>,
    ) -> bool {
        self.request
            .try_send(Trace {
                ticket,
                id,
                parents,
                children,
            })
            .is_ok()
    }

    pub(crate) fn reports(&self, out: &mut Reports) {
        out.append(&mut self.completed.lock().unwrap());
    }
}

pub(super) struct IndexWriter {
    send: Option<mpsc::SyncSender<()>>,
    join: Option<JoinHandle<()>>,
    catalogue: Catalogue,
}

impl IndexWriter {
    pub(super) fn refresh(&self) {
        let mut pending = self.catalogue.pending.0.lock().unwrap();
        if self.send.as_ref().unwrap().try_send(()).is_ok() {
            *pending += 1;
        }
    }
}

impl Drop for IndexWriter {
    fn drop(&mut self) {
        self.send.take();
        if self.join.take().unwrap().join().is_err() {
            log::error!("anti-dupe history index writer panicked");
            *self.catalogue.pending.0.lock().unwrap() = 0;
            self.catalogue.pending.1.notify_all();
        }
    }
}

impl RecordKind {
    fn ids(&self, mut visit: impl FnMut(u64)) {
        match self {
            Self::Minted(mint) => {
                visit(mint.id.raw());
                if let horizon_core::provenance::Location::Nested { within, .. } = mint.at {
                    visit(within.raw());
                }
            }
            Self::Mint { id, entry, .. }
            | Self::Split { id, entry, .. }
            | Self::Move { id, entry } => {
                visit(*id);
                visit(entry.parent);
                if let crate::ledger::LocationKey::Nested(parent, _) = entry.home {
                    visit(parent);
                }
            }
            Self::Merge { id, into } => {
                visit(*id);
                visit(*into);
            }
            Self::Load { ids, .. } | Self::Seal { ids, .. } => ids.iter().copied().for_each(visit),
            Self::Consume { id }
            | Self::Retire { id }
            | Self::Pending { id, .. }
            | Self::ClearPending { id }
            | Self::ClearCandidate { id, .. } => visit(*id),
        }
    }

    fn describe(&self, target: u64) -> Option<String> {
        let found = match self {
            Self::Load { ids, .. } | Self::Seal { ids, .. } => ids.contains(&target),
            _ => {
                let mut found = false;
                self.ids(|id| found |= id == target);
                found
            }
        };
        found.then(|| match self {
            Self::Load {
                place, unloaded, ..
            } => format!("load/unload {place:?} unloaded={unloaded}"),
            Self::Seal { place, .. } => format!("seal {place:?}"),
            _ => format!("{self:?}"),
        })
    }
}
