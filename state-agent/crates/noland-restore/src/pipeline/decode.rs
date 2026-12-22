//! Bounded, restore-owned decode workers. CPU-heavy authentication/decompression
//! must not serialize every pack on the task polling the download window.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Instant;

use noland_crypto::MasterKey;
use noland_pack::PackStreamDecoder;
use noland_state_core::{Result, StateError};
use noland_storage::DownloadStreamConsumer;
use tokio::sync::{mpsc, oneshot};

use super::{elapsed_us, AssemblyMessage, PackJob, PipelineIoMetrics};

pub(super) const INPUT_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub(super) struct DecodeStats {
    pub ranges: super::ranges::Counters,
    assembled: AtomicU64,
    max_assembly_tail_us: AtomicU64,
    max_stream_us: AtomicU64,
    delivery: super::bandwidth::Delivery,
    pub jobs: std::sync::OnceLock<std::sync::Weak<super::dispatch::Jobs>>,
    decode_us: AtomicU64,
    dispatch_wait_us: AtomicU64,
    input_wait_us: AtomicU64,
    active: AtomicU64,
    peak: AtomicU64,
}

impl DecodeStats {
    pub fn snapshot(&self, io: &mut PipelineIoMetrics) {
        self.delivery.snapshot(&mut io.transfer);
        self.ranges.snapshot(io);
        io.transfer.packs_assembled = self.assembled.load(Ordering::Relaxed);
        io.transfer.max_assembly_tail_us = self.max_assembly_tail_us.load(Ordering::Relaxed);
        io.transfer.max_stream_us = self.max_stream_us.load(Ordering::Relaxed);
        io.pack_decode_us = self.decode_us.load(Ordering::Relaxed);
        io.decode_dispatch_wait_us = self.dispatch_wait_us.load(Ordering::Relaxed);
        io.decoder_input_wait_us = self.input_wait_us.load(Ordering::Relaxed);
        io.peak_decode_workers = self.peak.load(Ordering::Relaxed);
    }
}

// One completion fence per pack, shared by its ranges, queued records and active
// writes. No payloads, file handles, waits, or per-pack list survive a write.
pub(super) struct Fence {
    remaining: AtomicU64,
    started: std::sync::atomic::AtomicBool,
    stats: Arc<DecodeStats>,
    opened: Instant,
    decoded: std::sync::OnceLock<Instant>,
}

impl Drop for Fence {
    fn drop(&mut self) {
        if let Some(decoded) = self.decoded.get() {
            self.stats
                .max_assembly_tail_us
                .fetch_max(elapsed_us(*decoded), Ordering::Relaxed);
            self.stats.assembled.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Fence {
    pub fn new(stats: Arc<DecodeStats>, count: usize) -> Arc<Self> {
        Arc::new(Self {
            stats,
            remaining: AtomicU64::new(count as u64),
            started: Default::default(),
            opened: Instant::now(),
            decoded: Default::default(),
        })
    }
    #[cfg(test)]
    pub(super) fn fixture() -> Arc<Self> {
        Self::new(Default::default(), 1)
    }
}

enum Work {
    Range([u8; noland_pack::PACK_HEADER_LEN as usize], u64, u64),
    Restart,
    Write(Vec<u8>),
    Finish,
    #[cfg(test)]
    Test(Box<dyn FnOnce() + Send>),
}

// One transferable decoder state per admitted stream. An async caller holds
// the ordering lock while the state moves through a worker and back. Never
// occupy a worker while waiting for input or an assembly channel credit.
struct Stream {
    fence: Arc<Fence>,
    pending: Option<PackJob>,
    size: u64,
    needs_restart: bool,
    master: MasterKey,
    decoder: Option<PackStreamDecoder>,
    idle_since: Instant,
}

impl Stream {
    fn step(
        &mut self,
        work: Work,
        offset: usize,
    ) -> Result<(Option<AssemblyMessage>, Option<(Work, usize)>)> {
        if self.needs_restart && !matches!(work, Work::Restart) {
            return Err(cancelled());
        }
        match work {
            Work::Range(header, start, end) => {
                self.decoder
                    .as_mut()
                    .ok_or_else(cancelled)?
                    .begin_range(&header, start, end)?;
            }
            Work::Restart => {
                // Transfer the selected index once. A malformed first index
                // cannot be retried as an empty one after ownership moves.
                self.decoder = Some(match self.decoder.take() {
                    Some(decoder) => decoder.restart(),
                    None => {
                        let job = self.pending.take().ok_or_else(cancelled)?;
                        PackStreamDecoder::new(&job.id, job.entries)?
                    }
                });
                self.needs_restart = false;
            }
            Work::Write(bytes) => {
                let decoder = self.decoder.as_mut().ok_or_else(cancelled)?;
                let end = bytes
                    .len()
                    .min(offset.saturating_add(decoder.next_record_input_limit()));
                if end <= offset {
                    return Err(StateError::Integrity("empty decoder step".into()));
                }
                let mut message = None;
                decoder.push_owned(&bytes[offset..end], &self.master, |entry, plain| {
                    message = Some(AssemblyMessage::Chunk(
                        entry.chunk_hash.clone(),
                        plain,
                        Arc::clone(&self.fence),
                    ));
                    Ok(())
                })?;
                let more = (end < bytes.len()).then_some((Work::Write(bytes), end));
                return Ok((message, more));
            }
            Work::Finish => {
                let decoder = self.decoder.as_ref().ok_or_else(cancelled)?;
                decoder.finish()?;
                if decoder.received_bytes() < self.size {
                    return Err(StateError::Integrity("streamed pack size mismatch".into()));
                }
                self.fence
                    .stats
                    .max_stream_us
                    .fetch_max(elapsed_us(self.fence.opened), Ordering::Relaxed);
                if self.fence.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
                    return Ok((None, None));
                }
                self.fence.decoded.get_or_init(Instant::now);
                self.fence.stats.delivery.decoded();
                return Ok((Some(AssemblyMessage::Flush), None));
            }
            #[cfg(test)]
            Work::Test(work) => work(),
        }
        Ok((None, None))
    }
}

pub(super) struct StreamConsumer {
    stream: tokio::sync::Mutex<Option<Box<Stream>>>,
    output: mpsc::Sender<AssemblyMessage>,
    queue_wait_us: Arc<AtomicU64>,
    stats: Arc<DecodeStats>,
    received: AtomicU64,
    started: std::sync::atomic::AtomicBool,
}

impl StreamConsumer {
    pub fn new(
        job: PackJob,
        master: &MasterKey,
        output: mpsc::Sender<AssemblyMessage>,
        queue_wait_us: Arc<AtomicU64>,
        stats: Arc<DecodeStats>,
    ) -> Result<Self> {
        Self::part(job, master, output, queue_wait_us, Fence::new(stats, 1))
    }
    pub fn part(
        job: PackJob,
        master: &MasterKey,
        output: mpsc::Sender<AssemblyMessage>,
        queue_wait_us: Arc<AtomicU64>,
        fence: Arc<Fence>,
    ) -> Result<Self> {
        let stats = Arc::clone(&fence.stats);
        // Count admitted decoder contexts, including those awaiting input.
        let active = stats.active.fetch_add(1, Ordering::Relaxed) + 1;
        stats
            .delivery
            .start(!fence.started.swap(true, Ordering::Relaxed));
        stats.peak.fetch_max(active, Ordering::Relaxed);
        Ok(Self {
            stream: tokio::sync::Mutex::new(Some(Box::new(Stream {
                fence,
                size: job.size,
                pending: Some(job),
                needs_restart: false,
                master: master.clone(),
                decoder: None,
                idle_since: Instant::now(),
            }))),
            output,
            queue_wait_us,
            stats,
            received: AtomicU64::new(0),
            started: std::sync::atomic::AtomicBool::new(false),
        })
    }

    async fn request(&self, work: Work) -> Result<()> {
        let jobs = self
            .stats
            .jobs
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(cancelled)?;
        let mut slot = self.stream.lock().await;
        let mut stream = slot.take().ok_or_else(cancelled)?;
        self.stats
            .input_wait_us
            .fetch_add(elapsed_us(stream.idle_since), Ordering::Relaxed);
        let finish = matches!(work, Work::Finish);
        let mut next = Some((work, 0));
        while let Some((work, offset)) = next.take() {
            let (reply, receive) = oneshot::channel();
            let stats = self.stats.clone();
            let queued = Instant::now();
            jobs.decode(move || {
                if reply.is_closed() {
                    return;
                }
                stats
                    .dispatch_wait_us
                    .fetch_add(elapsed_us(queued), Ordering::Relaxed);
                let started = Instant::now();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    stream.step(work, offset)
                }))
                .unwrap_or_else(|_| Err(StateError::Storage("restore decoder panicked".into())));
                stats
                    .decode_us
                    .fetch_add(elapsed_us(started), Ordering::Relaxed);
                let _ = reply.send((stream, result));
            });
            let (returned, result) = receive.await.map_err(|_| cancelled())?;
            stream = returned;
            let (message, remaining) = match result {
                Ok(step) => step,
                Err(error) => {
                    // The provider may restart a failed attempt on the same
                    // consumer. Only Restart may create a new cipher stream.
                    stream.needs_restart = true;
                    *slot = Some(stream);
                    return Err(error);
                }
            };
            self.received.store(
                stream.decoder.as_ref().map_or(0, |d| d.received_bytes()),
                Ordering::Relaxed,
            );
            if let Some(message) = message {
                let queued = Instant::now();
                self.output.send(message).await.map_err(|_| cancelled())?;
                self.queue_wait_us
                    .fetch_add(elapsed_us(queued), Ordering::Relaxed);
            }
            next = remaining;
        }
        if !finish {
            stream.idle_since = Instant::now();
            *slot = Some(stream);
        }
        Ok(())
    }

    pub fn received_bytes(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }
    pub async fn begin_range(
        &self,
        header: [u8; noland_pack::PACK_HEADER_LEN as usize],
        start: u64,
        end: u64,
    ) -> Result<()> {
        self.request(Work::Range(header, start, end)).await
    }
}

fn cancelled() -> StateError {
    StateError::Storage("restore decoding cancelled".into())
}

#[async_trait::async_trait]
impl DownloadStreamConsumer for StreamConsumer {
    async fn restart(&self) -> Result<()> {
        if self.started.swap(true, Ordering::Relaxed) {
            self.stats.delivery.restart();
        }
        self.request(Work::Restart).await
    }
    async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.stats.delivery.record(bytes.len());
        for bytes in bytes.chunks(INPUT_BYTES) {
            self.request(Work::Write(bytes.to_vec())).await?;
        }
        Ok(())
    }
    async fn finish(&self) -> Result<()> {
        self.request(Work::Finish).await
    }
}

impl Drop for StreamConsumer {
    fn drop(&mut self) {
        self.stats.delivery.stop();
        self.stats.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    fn job() -> PackJob {
        PackJob {
            id: uuid::Uuid::new_v4().to_string(),
            entries: Vec::new(),
            size: 0,
            priority: super::super::RestorePriority::Critical,
            first_use: (0, 0),
            selected_chunk_references: 0,
            selected_plaintext_bytes: 0,
        }
    }

    fn pool(stats: &DecodeStats, width: usize) -> super::super::verification::VerificationPool {
        let pool = super::super::verification::VerificationPool::new(width).unwrap();
        stats.jobs.set(Arc::downgrade(&pool.jobs)).unwrap();
        pool
    }

    #[tokio::test]
    async fn one_lane_decodes_publishes_and_resumes_while_provider_is_idle() {
        let stats = Arc::new(DecodeStats::default());
        let pool = pool(&stats, 1);
        let (output, _receiver) = mpsc::channel(1);
        let stream =
            StreamConsumer::new(job(), &MasterKey::generate(), output, Arc::default(), stats)
                .unwrap();
        let identify = || async {
            let (tx, rx) = oneshot::channel();
            stream
                .request(Work::Test(Box::new(move || {
                    tx.send(std::thread::current().id()).unwrap()
                })))
                .await
                .unwrap();
            rx.await.unwrap()
        };
        let id = identify().await;
        let (tx, rx) = oneshot::channel();
        let batch = pool.jobs.start(vec![Some(tx)], 1, |tx| {
            tx.take()
                .unwrap()
                .send(std::thread::current().id())
                .unwrap();
            Ok(())
        });
        assert_eq!(rx.await.unwrap(), id);
        batch.join().unwrap();
        assert_eq!(identify().await, id);
    }

    #[tokio::test]
    async fn decode_workers_run_concurrently_without_blocking_the_single_thread_executor() {
        let key = MasterKey::generate();
        let stats = Arc::new(DecodeStats::default());
        let _pool = pool(&stats, 2);
        let (output, _receiver) = mpsc::channel(1);
        let first = StreamConsumer::new(
            job(),
            &key,
            output.clone(),
            Arc::default(),
            Arc::clone(&stats),
        )
        .unwrap();
        let second =
            StreamConsumer::new(job(), &key, output, Arc::default(), Arc::clone(&stats)).unwrap();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let (started_a, running_a) = oneshot::channel();
        let (started_b, running_b) = oneshot::channel();
        let work = |started: oneshot::Sender<std::thread::ThreadId>| {
            let release = Arc::clone(&release);
            Work::Test(Box::new(move || {
                let _ = started.send(std::thread::current().id());
                let (lock, notify) = &*release;
                let (released, _) = notify
                    .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |ready| {
                        !*ready
                    })
                    .unwrap();
                assert!(*released, "decoder blocked its caller or another decoder");
            }))
        };
        let observe = async {
            let (a, b) = tokio::join!(running_a, running_b);
            assert_ne!(a.as_ref().unwrap(), b.as_ref().unwrap());
            assert_ne!(*a.as_ref().unwrap(), std::thread::current().id());
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
        };
        let (a, b, ()) = tokio::join!(
            first.request(work(started_a)),
            second.request(work(started_b)),
            observe
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(stats.peak.load(Ordering::Relaxed), 2);
        drop(first);
        drop(second);
        assert_eq!(stats.active.load(Ordering::Relaxed), 0);
    }

    fn encrypted_fixture() -> (std::path::PathBuf, MasterKey, PackJob, Vec<u8>) {
        let root =
            std::env::temp_dir().join(format!("noland-decode-test-{}", uuid::Uuid::new_v4()));
        let key = MasterKey::generate();
        let payload = b"authenticated fixture".to_vec();
        let pack = noland_pack::pack_chunks(
            &root,
            &key,
            vec![(noland_cas::blake3_hex(&payload), payload)],
            |_| false,
        )
        .unwrap()
        .remove(0);
        let bytes = std::fs::read(&pack.path).unwrap();
        let job = PackJob {
            id: pack.pack_id,
            entries: pack.entries,
            size: bytes.len() as u64,
            priority: super::super::RestorePriority::Critical,
            first_use: (0, 0),
            selected_chunk_references: 1,
            selected_plaintext_bytes: 21,
        };
        (root, key, job, bytes)
    }

    #[tokio::test]
    async fn cancellation_joins_a_decoder_blocked_on_a_full_assembly_queue() {
        let (root, key, job, bytes) = encrypted_fixture();
        let stats = Arc::new(DecodeStats::default());
        let _pool = pool(&stats, 1);
        let (output, mut receiver) = mpsc::channel(1);
        output.send(AssemblyMessage::Flush).await.unwrap();
        let consumer =
            StreamConsumer::new(job, &key, output, Arc::default(), Arc::clone(&stats)).unwrap();
        consumer.restart().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), consumer.write(&bytes))
                .await
                .is_err()
        );
        let started = Instant::now();
        drop(consumer);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(stats.active.load(Ordering::Relaxed), 0);
        assert!(matches!(
            receiver.recv().await,
            Some(AssemblyMessage::Flush)
        ));
        assert!(receiver.recv().await.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "isolated decoder setup and retry with a large synthetic index"]
    async fn decoder_restart_profile() {
        let (root, key, mut job, _) = encrypted_fixture();
        let first = job.entries.pop().unwrap();
        job.entries = (0..16384)
            .map(|i| {
                let mut entry = first.clone();
                entry.offset += 128 * i;
                entry
            })
            .collect();
        let (output, _rx) = mpsc::channel(1);
        let stats = Arc::new(DecodeStats::default());
        let _pool = pool(&stats, 1);
        let stream = StreamConsumer::new(job, &key, output, Arc::default(), stats).unwrap();
        let start = Instant::now();
        stream.restart().await.unwrap();
        let setup = start.elapsed();
        for _ in 0..3 {
            let start = Instant::now();
            for _ in 0..8 {
                stream.restart().await.unwrap();
            }
            println!("setup={setup:?} eight_restarts={:?}", start.elapsed());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn restart_resets_only_the_cipher_stream_and_authentication_is_still_mandatory() {
        let (root, key, job, bytes) = encrypted_fixture();
        let (output, mut receiver) = mpsc::channel(8);
        let stats = Arc::new(DecodeStats::default());
        let _pool = pool(&stats, 1);
        let consumer = StreamConsumer::new(job, &key, output, Arc::default(), stats).unwrap();
        consumer.restart().await.unwrap();
        consumer.write(&bytes).await.unwrap();
        consumer.restart().await.unwrap();
        assert_eq!(consumer.received_bytes(), 0);
        let mut tampered = bytes.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(consumer.write(&tampered).await.is_err());
        assert!(consumer.finish().await.is_err());
        assert!(consumer.write(&bytes).await.is_err());
        consumer.restart().await.unwrap();
        consumer.write(&bytes[..bytes.len() / 2]).await.unwrap();
        consumer.restart().await.unwrap();
        consumer.write(&bytes).await.unwrap();
        consumer.finish().await.unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(AssemblyMessage::Chunk(_, _, _))
        ));
        drop(consumer);
        assert!(matches!(
            receiver.recv().await,
            Some(AssemblyMessage::Chunk(_, _, _))
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(AssemblyMessage::Flush)
        ));
        assert!(receiver.recv().await.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
