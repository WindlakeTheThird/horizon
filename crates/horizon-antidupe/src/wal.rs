//! Durable allocation, WAL frames and compact checkpoints. The game thread owns ID reservations;
//! the writer thread owns WAL appends, syncs and checkpoint replacement.
mod codec;

use crate::ledger::{ActiveEntry, PendingCollision, PlaceKey, State, VehicleCounts, WatchedCounts};
use horizon_core::provenance::{Actor, MintSource, StackId};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const VERSION: u8 = 1;
const BATCH_VERSION: u8 = 2;
const MAX_SEQ: u64 = StackId::from_raw(u64::MAX).seq();
const ID_BLOCK: u64 = 4096;
const MAX_FRAME: usize = 64 * 1024 * 1024;
const STATE_FILE: &str = "id_state.bin";
const SNAPSHOT_FILE: &str = "snapshot.bin";
const WAL_FILE: &str = "wal.log";

#[derive(Debug)]
pub(crate) enum RecordKind {
    Mint {
        id: u64,
        entry: ActiveEntry,
        source: MintSource,
        actor: Option<Actor>,
    },
    Split {
        id: u64,
        entry: ActiveEntry,
        source: MintSource,
        actor: Option<Actor>,
    },
    Merge {
        id: u64,
        into: u64,
    },
    Move {
        id: u64,
        entry: ActiveEntry,
    },
    Consume {
        id: u64,
    },
    Retire {
        id: u64,
    },
    Load {
        place: PlaceKey,
        ids: HashSet<u64>,
        unloaded: bool,
    },
    Seal {
        place: PlaceKey,
        ids: HashSet<u64>,
        watched: Option<WatchedCounts>,
        vehicles: VehicleCounts,
    },
    Pending {
        id: u64,
        sight: PendingCollision,
    },
    ClearPending {
        id: u64,
    },
    ClearCandidate {
        id: u64,
        place: PlaceKey,
    },
}

pub(crate) struct Allocator {
    dir: PathBuf,
    instance: u16,
    next: u64,
    bound: u64,
    _lock: File,
}

impl Allocator {
    fn open(dir: &Path, instance: u16) -> io::Result<(Self, bool)> {
        fs::create_dir_all(dir)?;
        // Persist the directory entry too when the store is opened for the first time.
        if let Some(world) = dir.parent() {
            sync_dir(world)?;
            if let Some(parent) = world.parent().filter(|p| !p.as_os_str().is_empty()) {
                sync_dir(parent)?;
            }
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("ledger.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        let (bound, clean) = match fs::read(dir.join(STATE_FILE)) {
            Ok(bytes) => {
                let body = verify_crc(&bytes)?;
                if body.len() != 12 || body[0] != VERSION || body[11] > 1 {
                    return Err(invalid("invalid ID state"));
                }
                let old_instance = u16::from_le_bytes(body[1..3].try_into().unwrap());
                if old_instance != instance {
                    return Err(invalid(format!(
                        "antidupe.instance is {instance}, but this world uses {old_instance}; restore that setting"
                    )));
                }
                let bound = u64::from_le_bytes(body[3..11].try_into().unwrap());
                if bound > MAX_SEQ {
                    return Err(invalid("ID state exceeds available sequence numbers"));
                }
                (bound, body[11] == 1)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if dir.join(WAL_FILE).try_exists()? || dir.join(SNAPSHOT_FILE).try_exists()? {
                    return Err(invalid("missing id_state.bin for existing ledger"));
                }
                (0, true)
            }
            Err(err) => return Err(err),
        };
        Ok((
            Self {
                dir: dir.to_owned(),
                instance,
                next: bound + 1,
                bound,
                _lock: lock,
            },
            !clean,
        ))
    }

    fn persist(&self, bound: u64, clean: bool) -> io::Result<()> {
        let mut bytes = vec![VERSION];
        bytes.extend_from_slice(&self.instance.to_le_bytes());
        bytes.extend_from_slice(&bound.to_le_bytes());
        bytes.push(u8::from(clean));
        append_crc(&mut bytes);
        atomic_write(&self.dir, STATE_FILE, &bytes)
    }

    pub(crate) fn reserve(&mut self, count: u32) -> io::Result<Range<u64>> {
        if count == 0 {
            return Ok(0..0);
        }
        let count = u64::from(count);
        let last = self.next + count - 1;
        // Range<u64> cannot represent a range ending just after u64::MAX.
        let max = MAX_SEQ - u64::from(self.instance == 4095);
        if last > max {
            return Err(io::Error::other("anti-dupe ID space exhausted"));
        }
        if last > self.bound {
            let bound = (self.next - 1 + count.max(ID_BLOCK)).min(max);
            self.persist(bound, false)?;
            self.bound = bound;
        }
        let start = StackId::new(self.instance, self.next).raw();
        self.next = last + 1;
        Ok(start..start + count)
    }

    pub(crate) fn skip_through(&mut self, seq: u64) -> io::Result<()> {
        if seq > self.bound {
            self.persist(seq, false)?;
            self.bound = seq;
        }
        self.next = self.next.max(seq + 1);
        Ok(())
    }

    pub(crate) fn clean_shutdown(&self) -> io::Result<()> {
        self.persist(self.bound, true)
    }
}

pub(crate) fn open(
    dir: &Path,
    instance: u16,
    flush_period: Duration,
) -> io::Result<(State, Allocator, Writer, bool)> {
    let (allocator, mut post_crash) = Allocator::open(dir, instance)?;
    // Publish the ID state first so an interrupted initial open can be retried.
    allocator.persist(allocator.bound, false)?;
    let (mut state, generation) = match fs::read(dir.join(SNAPSHOT_FILE)) {
        Ok(bytes) => codec::read_snapshot(verify_crc(&bytes)?, instance)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => (State::new(instance), 0),
        Err(err) => return Err(err),
    };
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(WAL_FILE))?;
    let replay = replay(&mut file, &mut state, generation)?;
    // No saved holder remains resident across a process restart.
    for saved in state.sealed_places.values_mut() {
        saved.sealed = true;
    }
    if state.high_water_seq > allocator.bound {
        return Err(invalid(
            "ledger high-water mark exceeds the durable ID bound",
        ));
    }
    // The file can be empty after a crash between truncation and the new generation marker.
    match replay {
        Replay::Current => {}
        Replay::Reset => reset_wal(&mut file, generation)?,
        Replay::Torn { valid, marker } => {
            log::warn!("truncating torn anti-dupe WAL tail at byte {valid}");
            file.set_len(valid)?;
            file.sync_all()?;
            if !marker {
                reset_wal(&mut file, generation)?;
            }
            post_crash = true;
        }
    }
    drop(file);
    let file = OpenOptions::new().append(true).open(dir.join(WAL_FILE))?;
    let writer = Writer::start(dir.to_owned(), file, generation, flush_period)?;
    Ok((state, allocator, writer, post_crash))
}

enum Replay {
    Current,
    Reset,
    Torn { valid: u64, marker: bool },
}

fn replay(file: &mut File, state: &mut State, generation: u64) -> io::Result<Replay> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(Replay::Reset);
    }
    let mut reader = BufReader::new(file);
    let mut valid = 0u64;
    while valid < len {
        let marker = valid != 0;
        let remaining = len - valid;
        if remaining < 9 {
            return Ok(Replay::Torn { valid, marker });
        }
        let mut header = [0; 5];
        reader.read_exact(&mut header)?;
        if header[0] != VERSION && (valid == 0 || header[0] != BATCH_VERSION) {
            return Err(invalid(format!(
                "unsupported anti-dupe WAL version {}",
                header[0]
            )));
        }
        let size = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
        if size as u64 + 9 > remaining {
            return Ok(Replay::Torn { valid, marker });
        }
        if size > MAX_FRAME {
            return Err(invalid("anti-dupe WAL record is too large"));
        }
        let mut bytes = header.to_vec();
        bytes.resize(5 + size + 4, 0);
        reader.read_exact(&mut bytes[5..])?;
        let end = valid + bytes.len() as u64;
        let body = match verify_crc(&bytes) {
            Ok(bytes) => &bytes[5..],
            Err(_) if end == len => return Ok(Replay::Torn { valid, marker }),
            Err(err) => return Err(err),
        };
        if !marker {
            let old = codec::read_marker(body)?;
            if old < generation {
                // The snapshot became durable before its included WAL was truncated.
                return Ok(Replay::Reset);
            }
            if old != generation {
                return Err(invalid("anti-dupe WAL is newer than its snapshot"));
            }
        } else if header[0] == BATCH_VERSION {
            // Decode the complete batch before applying any of its records.
            let (tick, records) = codec::read_batch(body)?;
            for record in records {
                state.apply(tick, &record);
            }
        } else {
            let (tick, record) = codec::read_record(body)?;
            state.apply(tick, &record);
        }
        valid = end;
    }
    Ok(Replay::Current)
}

fn write_frame(file: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    write_versioned_frame(file, VERSION, payload)
}

fn write_versioned_frame(file: &mut impl Write, version: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(invalid("anti-dupe WAL record is too large"));
    }
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.push(version);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    append_crc(&mut frame);
    file.write_all(&frame)
}

fn reset_wal(file: &mut File, generation: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    file.set_len(0)?;
    // Keep the old generation distinguishable from the new one even across a power loss here.
    file.sync_all()?;
    file.seek(SeekFrom::Start(0))?;
    write_frame(file, &codec::marker(generation))?;
    file.sync_all()
}

fn append_crc(bytes: &mut Vec<u8>) {
    bytes.extend_from_slice(&crc32fast::hash(bytes).to_le_bytes());
}

fn verify_crc(bytes: &[u8]) -> io::Result<&[u8]> {
    let (data, crc) = bytes
        .split_at_checked(bytes.len().saturating_sub(4))
        .unwrap();
    if crc.len() != 4 || crc32fast::hash(data).to_le_bytes() != crc {
        return Err(invalid("anti-dupe storage CRC mismatch"));
    }
    Ok(data)
}

fn atomic_write(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, dir.join(name))?;
    sync_dir(dir)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub(super) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

enum Work {
    Append {
        tick: u64,
        wall_ms: u64,
        records: Vec<RecordKind>,
    },
    Checkpoint {
        data: Vec<u8>,
        shutdown: bool,
        ack: mpsc::Sender<io::Result<()>>,
    },
}

#[derive(Default)]
struct WriterHealth {
    degraded: bool,
    failures: Vec<String>,
}

impl WriterHealth {
    fn fail(&mut self, path: &Path, action: &str, err: &io::Error) {
        if !self.degraded {
            self.degraded = true;
            let detail = format!(
                "anti-dupe storage at {} degraded during {action}: {err}",
                path.display()
            );
            log::error!("{detail}");
            self.failures.push(detail);
        }
    }
}

pub(crate) struct Writer {
    tx: Option<SyncSender<Work>>,
    join: Option<JoinHandle<()>>,
    health: Arc<Mutex<WriterHealth>>,
}

impl Writer {
    fn start(dir: PathBuf, file: File, generation: u64, period: Duration) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(256);
        let health = Arc::new(Mutex::new(WriterHealth::default()));
        let worker_health = health.clone();
        let join = thread::Builder::new()
            .name("horizon-antidupe-wal".into())
            .spawn(move || {
                run_writer(
                    dir,
                    BufWriter::new(file),
                    generation,
                    period,
                    rx,
                    worker_health,
                )
            })?;
        Ok(Self {
            tx: Some(tx),
            join: Some(join),
            health,
        })
    }

    pub(crate) fn append(&self, tick: u64, records: Vec<RecordKind>) -> io::Result<()> {
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.send(Work::Append {
            tick,
            wall_ms,
            records,
        })
    }

    pub(crate) fn checkpoint(&mut self, state: &State, shutdown: bool) -> io::Result<()> {
        let (ack, reply) = mpsc::channel();
        self.send(Work::Checkpoint {
            data: codec::snapshot(state)?,
            shutdown,
            ack,
        })?;
        let result = reply
            .recv()
            .map_err(|_| io::Error::other("anti-dupe WAL writer stopped"))?;
        if shutdown {
            self.join();
        }
        result
    }

    pub(crate) fn is_degraded(&self) -> bool {
        self.health.lock().unwrap().degraded
    }

    pub(crate) fn take_failures(&self) -> Vec<String> {
        std::mem::take(&mut self.health.lock().unwrap().failures)
    }

    fn send(&self, work: Work) -> io::Result<()> {
        self.tx
            .as_ref()
            .ok_or_else(|| io::Error::other("anti-dupe WAL writer stopped"))?
            .send(work)
            .map_err(|_| io::Error::other("anti-dupe WAL writer stopped"))
    }

    fn join(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            log::error!("anti-dupe WAL writer panicked");
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.join();
    }
}

fn sync_wal(wal: &mut BufWriter<File>) -> io::Result<()> {
    wal.flush()?;
    wal.get_ref().sync_all()
}

fn run_writer(
    dir: PathBuf,
    mut wal: BufWriter<File>,
    mut generation: u64,
    period: Duration,
    rx: Receiver<Work>,
    health: Arc<Mutex<WriterHealth>>,
) {
    let mut synced_at = Instant::now();
    let mut dirty = false;
    let mut degraded = false;
    let report = |action, err: &io::Error| health.lock().unwrap().fail(&dir, action, err);
    loop {
        if synced_at.elapsed() >= period {
            if dirty && !degraded {
                if let Err(err) = sync_wal(&mut wal) {
                    report("WAL sync", &err);
                    degraded = true;
                }
                dirty = false;
            }
            synced_at = Instant::now();
        }
        match rx.recv_timeout(period.saturating_sub(synced_at.elapsed())) {
            Ok(Work::Append {
                tick,
                wall_ms,
                records,
            }) if !degraded => {
                let result = codec::batch(tick, wall_ms, &records)
                    .and_then(|payload| write_versioned_frame(&mut wal, BATCH_VERSION, &payload));
                if let Err(err) = result {
                    report("WAL append", &err);
                    degraded = true;
                } else {
                    dirty = true;
                }
            }
            Ok(Work::Append { .. }) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Work::Checkpoint {
                data,
                shutdown,
                ack,
            }) => {
                if dirty
                    && !degraded
                    && let Err(err) = sync_wal(&mut wal)
                {
                    report("WAL sync", &err);
                    degraded = true;
                }
                let result = commit_snapshot(&dir, &mut generation, &data);
                match result {
                    Ok(file) => {
                        // Discard the old buffer verbatim, including after a failed write.
                        let _ = std::mem::replace(&mut wal, BufWriter::new(file)).into_parts();
                        if degraded {
                            log::info!("anti-dupe storage at {} recovered", dir.display());
                        }
                        degraded = false;
                        health.lock().unwrap().degraded = false;
                        dirty = false;
                        synced_at = Instant::now();
                        let _ = ack.send(Ok(()));
                    }
                    Err(err) => {
                        report("checkpoint", &err);
                        degraded = true;
                        let _ = ack.send(Err(err));
                    }
                }
                if shutdown {
                    let _ = wal.into_parts();
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if dirty
                    && !degraded
                    && let Err(err) = sync_wal(&mut wal)
                {
                    report("final WAL sync", &err);
                }
                let _ = wal.into_parts();
                return;
            }
        }
    }
}

fn commit_snapshot(dir: &Path, generation: &mut u64, data: &[u8]) -> io::Result<File> {
    let next = generation
        .checked_add(1)
        .ok_or_else(|| invalid("snapshot generation exhausted"))?;
    let mut bytes = Vec::with_capacity(data.len() + 13);
    bytes.push(VERSION);
    bytes.extend_from_slice(&next.to_le_bytes());
    bytes.extend_from_slice(data);
    append_crc(&mut bytes);
    atomic_write(dir, SNAPSHOT_FILE, &bytes)?;
    // The snapshot is authoritative once renamed. Retrying after a failed WAL
    // replacement must advance past that snapshot's generation as well.
    *generation = next;
    let mut marker = Vec::new();
    write_frame(&mut marker, &codec::marker(next))?;
    atomic_write(dir, WAL_FILE, &marker)?;
    OpenOptions::new().append(true).open(dir.join(WAL_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_appends_are_reported_and_reopened_wal_accepts_new_batches() {
        let root =
            std::env::temp_dir().join(format!("horizon-antidupe-writer-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let result = std::panic::catch_unwind(|| {
            let period = Duration::from_secs(60);
            let (mut state, mut allocator, writer, _) = open(&root, 0, period).unwrap();
            let generation = 0;
            drop(writer);
            // A read-only file descriptor deterministically fails actual WAL writes.
            let readonly = File::open(root.join(WAL_FILE)).unwrap();
            let mut writer = Writer::start(root.clone(), readonly, generation, period).unwrap();
            let id = allocator.reserve(2).unwrap().start;
            writer.append(1, vec![RecordKind::Retire { id }]).unwrap();
            state.apply(1, &RecordKind::Retire { id });
            writer.checkpoint(&state, false).unwrap();
            assert_eq!(writer.take_failures().len(), 1);
            assert!(writer.take_failures().is_empty());
            writer
                .append(2, vec![RecordKind::Retire { id: id + 1 }])
                .unwrap();
            drop(writer);
            drop(allocator);
            let (recovered, _, _, _) = open(&root, 0, period).unwrap();
            assert_eq!(recovered.high_water_seq, id + 1);
            assert!(recovered.terminal.contains_key(&(id + 1)));
        });
        for name in [WAL_FILE, SNAPSHOT_FILE, STATE_FILE, "ledger.lock"] {
            if let Err(err) = fs::remove_file(root.join(name)) {
                assert_eq!(err.kind(), io::ErrorKind::NotFound);
            }
        }
        fs::remove_dir(&root).unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}
