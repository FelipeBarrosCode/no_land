// SPDX-License-Identifier: GPL-3.0-only
//! Keep one scheduler job and journal receipt per immutable pack. Split only
//! at record boundaries and only spend decoder slots left idle by pack count.
use super::*;
use noland_pack::PACK_HEADER_LEN as HEADER;
use noland_storage::link::Profile;
use noland_storage::DownloadStreamConsumer;
use std::path::Path;

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Metrics {
    pub indexed_bytes: u64,
    pub selected_ciphertext_bytes: u64,
    pub received_bytes: u64,
    pub utilization: Option<f64>,
    pub amplification: Option<f64>,
    pub range_requests: u64,
    pub ranged_packs: u64,
    pub striped_packs: u64,
}

#[derive(Default)]
pub(super) struct Counters {
    indexed: AtomicU64,
    selected: AtomicU64,
    headers: AtomicU64,
    requests: AtomicU64,
    ranged: AtomicU64,
    striped: AtomicU64,
}
impl Counters {
    pub fn snapshot(&self, io: &mut PipelineIoMetrics) {
        let selected = self.selected.load(Ordering::Relaxed);
        let actual = io
            .transfer
            .delivered_bytes
            .saturating_add(self.headers.load(Ordering::Relaxed));
        io.pack_fetch = Metrics {
            indexed_bytes: self.indexed.load(Ordering::Relaxed),
            selected_ciphertext_bytes: selected,
            received_bytes: actual,
            utilization: (actual > 0).then(|| selected as f64 / actual as f64),
            amplification: (selected > 0).then(|| actual as f64 / selected as f64),
            range_requests: self.requests.load(Ordering::Relaxed),
            ranged_packs: self.ranged.load(Ordering::Relaxed),
            striped_packs: self.striped.load(Ordering::Relaxed),
        };
    }
}

pub(super) fn selected(job: &PackJob) -> Result<u64> {
    job.entries.iter().try_fold(HEADER, |n, e| {
        n.checked_add(e.record_end()? - e.offset)
            .ok_or_else(|| StateError::Integrity("selected pack bytes overflow".into()))
    })
}

#[derive(Clone, Copy, Default)]
pub(super) struct Policy {
    link: Option<Profile>,
    width: usize,
}
impl Policy {
    pub async fn prepare(
        provider: &dyn SharedStorageProvider,
        jobs: &[PackJob],
        slots: usize,
        budget: u64,
        stats: &DecodeStats,
    ) -> Result<Self> {
        let mut indexed = 0u64;
        let mut required = 0u64;
        for job in jobs {
            indexed = indexed.saturating_add(job.size);
            required = required.saturating_add(selected(job)?);
        }
        stats.ranges.indexed.store(indexed, Ordering::Relaxed);
        stats.ranges.selected.store(required, Ordering::Relaxed);
        if jobs.is_empty() || !provider.supports_streaming_downloads() {
            return Ok(Self::default());
        }
        let link = provider.prepare_download(indexed).await;
        let lanes = slots
            .min((budget / DECODER_RECORD_BYTES) as usize)
            .min(link.map_or(1, |p| p.slots));
        let width = match lanes / jobs.len() {
            0..=1 => 1,
            2..=3 => 2,
            _ => 4,
        };
        Ok(Self { link, width })
    }

    fn plan(self, job: &mut PackJob) -> Result<Vec<Span>> {
        let Some(link) = self.link else {
            return Ok(vec![]);
        };
        if job.entries.is_empty() {
            return Ok(vec![]);
        }
        job.entries.sort_unstable_by_key(|e| e.offset);
        let cost = link.bytes_per_sec.saturating_mul(link.latency_us) / 1_000_000;
        let mut spans: Vec<Span> = Vec::new();
        // At most 32 direct requests. A highly fragmented pack falls back to a
        // single stream rather than triggering a request storm.
        let mut prev = HEADER;
        for e in &job.entries {
            let end = e.record_end()?;
            if e.offset < prev || end > job.size {
                return Err(bad());
            }
            if let Some(last) = spans.last_mut().filter(|_| e.offset - prev <= cost) {
                last.end = end;
                last.count += 1;
            } else {
                if spans.len() == 32 {
                    return Ok(vec![]);
                }
                spans.push(Span {
                    start: e.offset,
                    end,
                    count: 1,
                });
            }
            prev = end;
        }
        let wire = HEADER + spans.iter().map(|s| s.end - s.start).sum::<u64>();
        let rounds = spans.len().div_ceil(self.width) as u64 + 1;
        let range_cost = wire.saturating_add(rounds.saturating_mul(cost));
        if range_cost < job.size.saturating_add(cost).saturating_mul(85) / 100 {
            return Ok(spans);
        }
        // Only stripe large dense packs when independent jobs cannot fill
        // available slots and the extra round trips are small relative to data.
        if self.width < 2
            || link.bytes_per_sec < 18_750_000
            || job.size < 32 << 20
            || cost.saturating_mul(4) > job.size
            || job.entries.len() < 2
        {
            return Ok(vec![]);
        }
        let target = job.size.div_ceil(self.width as u64);
        spans.clear();
        for e in &job.entries {
            let end = e.record_end()?;
            if spans.len() < self.width
                && spans.last().is_none_or(|s| {
                    (s.end - s.start).abs_diff(target) <= (end - s.start).abs_diff(target)
                })
            {
                spans.push(Span {
                    start: e.offset,
                    end,
                    count: 1,
                });
            } else {
                let last = spans.last_mut().unwrap();
                last.end = end;
                last.count += 1;
            }
        }
        if spans.len() < 2 {
            spans.clear();
        }
        Ok(spans)
    }
}
struct Span {
    start: u64,
    end: u64,
    count: usize,
}
fn bad() -> StateError {
    StateError::Integrity("invalid or incomplete pack range".into())
}

struct Header<'a>(std::sync::Mutex<Vec<u8>>, &'a Counters);
#[async_trait::async_trait]
impl DownloadStreamConsumer for Header<'_> {
    fn byte_range(&self) -> Option<(u64, u64)> {
        Some((0, HEADER))
    }
    async fn restart(&self) -> Result<()> {
        self.0.lock().map_err(|_| bad())?.clear();
        self.1.requests.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.1
            .headers
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let mut data = self.0.lock().map_err(|_| bad())?;
        if bytes.len() > HEADER as usize - data.len() {
            return Err(bad());
        }
        data.extend_from_slice(bytes);
        Ok(())
    }
    async fn finish(&self) -> Result<()> {
        if self.0.lock().map_err(|_| bad())?.len() != HEADER as usize {
            return Err(bad());
        }
        Ok(())
    }
}
struct Part<'a> {
    decoder: StreamConsumer,
    span: Span,
    header: [u8; HEADER as usize],
    stats: &'a Counters,
}
#[async_trait::async_trait]
impl DownloadStreamConsumer for Part<'_> {
    fn byte_range(&self) -> Option<(u64, u64)> {
        Some((self.span.start, self.span.end - self.span.start))
    }
    async fn restart(&self) -> Result<()> {
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        self.decoder.restart().await?;
        self.decoder
            .begin_range(self.header, self.span.start, self.span.end)
            .await
    }
    async fn write(&self, bytes: &[u8]) -> Result<()> {
        if bytes.len() as u64 > self.span.end.saturating_sub(self.decoder.received_bytes()) {
            return Err(bad());
        }
        self.decoder.write(bytes).await
    }
    async fn finish(&self) -> Result<()> {
        if self.decoder.received_bytes() != self.span.end {
            return Err(bad());
        }
        self.decoder.finish().await
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch(
    policy: Policy,
    provider: &dyn SharedStorageProvider,
    key: &RemoteKey,
    scratch: &Path,
    mut job: PackJob,
    master: &MasterKey,
    sender: &tokio::sync::mpsc::Sender<AssemblyMessage>,
    wait: &Arc<AtomicU64>,
    stats: &Arc<DecodeStats>,
    observer: Option<&dyn DownloadObserver>,
) -> Result<u64> {
    let spans = policy.plan(&mut job)?;
    if spans.is_empty() {
        let consumer = StreamConsumer::new(
            job,
            master,
            sender.clone(),
            Arc::clone(wait),
            Arc::clone(stats),
        )?;
        provider
            .download_stream_observed(key, scratch, &consumer, observer)
            .await?;
        return Ok(consumer.received_bytes());
    }
    let counters = &stats.ranges;
    counters.ranged.fetch_add(1, Ordering::Relaxed);
    if spans.len() > 1 && policy.width > 1 {
        counters.striped.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(o) = observer {
        o.transfer_started()?;
    }
    let header = Header(Default::default(), counters);
    provider
        .download_stream_observed(key, scratch, &header, None)
        .await?;
    let header = header
        .0
        .into_inner()
        .map_err(|_| bad())?
        .try_into()
        .map_err(|_| bad())?;
    let fence = decode::Fence::new(Arc::clone(stats), spans.len());
    let decoder = |j| {
        StreamConsumer::part(
            j,
            master,
            sender.clone(),
            Arc::clone(wait),
            Arc::clone(&fence),
        )
    };
    let mut entries = job.entries.into_iter();
    let mut total = HEADER;
    let mut parts = spans.into_iter().map(|span| {
        let sub = PackJob {
            id: job.id.clone(),
            entries: entries.by_ref().take(span.count).collect(),
            size: span.end,
            priority: job.priority,
            first_use: job.first_use,
            selected_chunk_references: job.selected_chunk_references,
            selected_plaintext_bytes: job.selected_plaintext_bytes,
        };
        (span, sub)
    });
    let run = |item: Option<(Span, PackJob)>| async move {
        let Some((span, sub)) = item else {
            return Ok::<u64, StateError>(0);
        };
        let size = span.end - span.start;
        let part = Part {
            decoder: decoder(sub)?,
            span,
            header,
            stats: counters,
        };
        provider
            .download_stream_observed(key, scratch, &part, None)
            .await?;
        Ok(size)
    };
    let mut last = Instant::now();
    while let Some(first) = parts.next() {
        let second = if policy.width >= 2 {
            parts.next()
        } else {
            None
        };
        let (third, fourth) = if policy.width >= 4 {
            (parts.next(), parts.next())
        } else {
            (None, None)
        };
        let (a, b, c, d) =
            tokio::try_join!(run(Some(first)), run(second), run(third), run(fourth))?;
        total += a + b + c + d;
        if last.elapsed() >= std::time::Duration::from_millis(500) {
            if let Some(o) = observer {
                o.transfer_progress(total)?;
            }
            last = Instant::now();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use noland_storage::LocalStorage;
    fn job(id: &str, entries: Vec<PackIndexEntry>, size: u64) -> PackJob {
        PackJob {
            id: id.into(),
            entries,
            size,
            priority: RestorePriority::Critical,
            first_use: (0, 0),
            selected_chunk_references: 0,
            selected_plaintext_bytes: 0,
        }
    }
    #[tokio::test]
    async fn sparse_parallel_encrypted_records_use_one_header_and_reject_tampering() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        let master = MasterKey::generate();
        let a = b"first".to_vec();
        let b = b"last".to_vec();
        let gap: Vec<_> = (0..4096u32)
            .flat_map(|n| *blake3::hash(&n.to_le_bytes()).as_bytes())
            .collect();
        let pack = noland_pack::pack_chunks(
            &root,
            &master,
            [a.clone(), gap, b.clone()]
                .into_iter()
                .map(|data| (noland_cas::blake3_hex(&data), data)),
            |_| false,
        )
        .unwrap()
        .remove(0);
        let key = RemoteKey::new(&pack_key(&pack.pack_id));
        let path = root.join(key.as_str());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if pack.path != path {
            fs::rename(&pack.path, &path).unwrap();
        }
        let size = fs::metadata(&path).unwrap().len();
        let provider = LocalStorage::new(&root);
        let policy = Policy {
            link: Some(Profile {
                bytes_per_sec: 1_000_000,
                latency_us: 10,
                slots: 2,
            }),
            width: 2,
        };
        let mut all = job(&pack.pack_id, pack.entries.clone(), size);
        assert!(policy.plan(&mut all).unwrap().is_empty());
        for corrupt in [false, true] {
            let selected_job = job(
                &pack.pack_id,
                vec![pack.entries[2].clone(), pack.entries[0].clone()],
                size,
            );
            let expected = selected(&selected_job).unwrap();
            assert!(expected < size / 10);
            if corrupt {
                let mut bytes = fs::read(&path).unwrap();
                bytes[pack.entries[2].record_end().unwrap() as usize - 1] ^= 1;
                fs::write(&path, bytes).unwrap();
            }
            let stats = Arc::new(DecodeStats::default());
            let pool = VerificationPool::new(2).unwrap();
            stats.jobs.set(Arc::downgrade(&pool.jobs)).unwrap();
            let (out, mut rx) = tokio::sync::mpsc::channel(8);
            let result = fetch(
                policy,
                &provider,
                &key,
                &root,
                selected_job,
                &master,
                &out,
                &Arc::default(),
                &stats,
                None,
            )
            .await;
            if corrupt {
                assert!(result.is_err());
                continue;
            }
            assert_eq!(result.unwrap(), expected);
            let mut io = PipelineIoMetrics::default();
            stats.snapshot(&mut io);
            assert_eq!(io.pack_fetch.received_bytes, expected);
            assert_eq!(io.pack_fetch.range_requests, 3);
            assert_eq!(
                (io.transfer.packs_started, io.transfer.packs_decoded),
                (1, 1)
            );
            let mut data = vec![];
            while let Ok(msg) = rx.try_recv() {
                if let AssemblyMessage::Chunk(_, bytes, _) = msg {
                    data.push(bytes);
                }
            }
            data.sort();
            assert_eq!(data, vec![a.clone(), b.clone()]);
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn dense_stripes_require_spare_capacity_and_sparse_gaps_coalesce() {
        let mut offset = HEADER;
        let entries: Vec<_> = (0..8)
            .map(|_| {
                let entry = PackIndexEntry {
                    pack_id: "pack".into(),
                    chunk_hash: "a".into(),
                    offset,
                    ciphertext_len: 4 << 20,
                    plaintext_len: 4 << 20,
                    nonce: vec![0; noland_crypto::NONCE_LEN],
                    compression: Default::default(),
                };
                offset = entry.record_end().unwrap() + 128;
                entry
            })
            .collect();
        let mut j = job("pack", entries, offset - 128);
        let mut p = Policy {
            link: Some(Profile {
                bytes_per_sec: 100_000_000,
                latency_us: 1_000,
                slots: 4,
            }),
            width: 1,
        };
        assert!(p.plan(&mut j).unwrap().is_empty());
        p.width = 4;
        assert_eq!(p.plan(&mut j).unwrap().len(), 4);
        j.entries.truncate(2);
        let spans = p.plan(&mut j).unwrap();
        assert_eq!((spans.len(), spans[0].count), (1, 2));
    }
}
