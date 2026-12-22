// SPDX-License-Identifier: GPL-3.0-only
//! Directional bootstrap hints only. Real provider feedback and resource
//! admission always take precedence over a public edge measurement.
use crate::{AdaptiveConcurrency, ProviderCapabilities, ProviderKind};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) fn range_args(
    args: &mut Vec<String>,
    range: Option<(u64, u64)>,
) -> noland_state_core::Result<()> {
    if let Some((start, len)) = range {
        if len == 0
            || start
                .checked_add(len)
                .is_none_or(|end| end > i64::MAX as u64)
        {
            return Err(noland_state_core::StateError::Invalid(
                "invalid pack range".into(),
            ));
        }
        // Keep the exact-key stdin selector and single source root intact.
        args.splice(
            1..1,
            [
                "--offset".into(),
                start.to_string(),
                "--count".into(),
                len.to_string(),
            ],
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Profile {
    pub bytes_per_sec: u64,
    pub latency_us: u64,
    pub slots: usize,
}
impl Profile {
    // A directional measurement is a starting point. On a fast link allow
    // providers with high request parallelism to start up to one tier wider.
    fn initial_slots(self, caps: &ProviderCapabilities, upload: bool) -> usize {
        let (preferred, maximum) = if upload {
            (
                caps.preferred_upload_concurrency,
                caps.max_upload_concurrency,
            )
        } else {
            (
                caps.preferred_download_concurrency,
                caps.max_download_concurrency,
            )
        };
        let measured = self.slots;
        let target = if self.bytes_per_sec >= 62_500_000 {
            measured.max(preferred.min(measured * 2))
        } else if self.bytes_per_sec >= 18_750_000 {
            measured.max(preferred.min(measured + 2))
        } else {
            measured
        };
        target.min(maximum)
    }

    fn measured(rate: u64, latency_us: u64) -> Self {
        let slots = match rate / 125_000 {
            0..=9 => 1,
            10..=49 => 2,
            50..=149 => 3,
            150..=499 => 5,
            500..=999 => 8,
            _ => 16,
        };
        Self {
            bytes_per_sec: rate,
            latency_us,
            slots,
        }
    }
    /// Size new packs for roughly eight seconds per lane. Slow startup
    /// warrants longer runs; never enlarge the scheduler's reservation.
    pub fn pack_target(self, ceiling: u64) -> u64 {
        let horizon = self
            .latency_us
            .saturating_mul(12)
            .clamp(8_000_000, 30_000_000);
        let lane = self.bytes_per_sec / self.slots.max(1) as u64;
        let bytes =
            (u128::from(lane) * u128::from(horizon) / 1_000_000).min(u128::from(ceiling)) as u64;
        let quantum = 16 << 20;
        ceiling.min((bytes / quantum * quantum).max(64 << 20))
    }
    pub fn local() -> Self {
        Self {
            bytes_per_sec: 500_000_000,
            latency_us: 100,
            slots: 1,
        }
    }
    pub fn provider_pack_target(self, ceiling: u64, caps: Option<&ProviderCapabilities>) -> u64 {
        let target = self.pack_target(ceiling);
        let Some(caps) = caps else { return target };
        // Avoid many short-lived rclone children when parallelism increases.
        // Never round a pack beyond the preparation reservation. A target
        // exactly at the cutoff often seals just below it at a chunk boundary.
        let target = if self.bytes_per_sec >= 62_500_000 {
            target.max(caps.preferred_remote_object_size.unwrap_or(0).min(ceiling))
        } else {
            target
        };
        if caps.multipart_cutoff == Some(target) && self.slots >= 4 {
            return ceiling.min(target.saturating_add(16 << 20));
        }
        target
    }

    pub(crate) fn upload_parts(
        self,
        caps: &ProviderCapabilities,
        args: &[String],
        size: u64,
    ) -> usize {
        if caps.multipart_cutoff.is_none_or(|cutoff| size < cutoff) {
            return 1;
        }
        let limit = args
            .windows(2)
            .find(|w| {
                matches!(
                    w[0].as_str(),
                    "--s3-upload-concurrency"
                        | "--b2-upload-concurrency"
                        | "--azureblob-upload-concurrency"
                )
            })
            .and_then(|w| w[1].parse::<usize>().ok())
            .unwrap_or(1);
        let chunks = args.windows(2).find_map(|w| {
            if !matches!(
                w[0].as_str(),
                "--s3-chunk-size" | "--b2-chunk-size" | "--azureblob-chunk-size"
            ) {
                return None;
            }
            let mib = w[1].strip_suffix('M')?.parse::<u64>().ok()?;
            Some(size.div_ceil(mib.checked_mul(1 << 20)?.max(1)) as usize)
        });
        (self.slots / 2).clamp(1, limit.min(chunks.unwrap_or(1)).clamp(1, 4))
    }
    pub(crate) fn tune_upload(profile: Option<Self>, args: &mut [String], parts: usize) {
        for i in 1..args.len() {
            let flag = args[i - 1].as_str();
            if matches!(
                flag,
                "--s3-upload-concurrency"
                    | "--b2-upload-concurrency"
                    | "--azureblob-upload-concurrency"
            ) {
                args[i] = parts.to_string();
                continue;
            }
            let Some(profile) = profile else { continue };
            let mib = match flag {
                "--drive-chunk-size" => match profile.slots {
                    1 => 4,
                    2 => 8,
                    3 => 16,
                    4..=5 => 32,
                    _ => 64,
                },
                "--s3-chunk-size" | "--b2-chunk-size" => {
                    if profile.slots <= 2 {
                        8
                    } else {
                        32.min(64 / parts)
                    }
                }
                "--onedrive-chunk-size" => {
                    if profile.slots <= 2 {
                        5
                    } else {
                        20
                    }
                }
                _ => continue,
            };
            if let Some(old) = args[i]
                .strip_suffix('M')
                .and_then(|s| s.parse::<usize>().ok())
            {
                args[i] = format!("{}M", old.min(mib));
            }
        }
    }
}

struct Sample {
    route: Option<std::net::IpAddr>,
    provider: ProviderKind,
    upload: bool,
    at: Instant,
    rate: u64,
    latency: u64,
}
static HISTORY: Mutex<Vec<Sample>> = Mutex::new(Vec::new());
const TTL: Duration = Duration::from_secs(900);
// Ask the kernel for the selected source address. UDP connect performs a
// route lookup without sending any payload. The address stays process-local.
fn route() -> Option<std::net::IpAddr> {
    if cfg!(test) {
        return None;
    }
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("1.1.1.1:443").ok()?;
    Some(socket.local_addr().ok()?.ip())
}
pub fn observe(
    provider: ProviderKind,
    upload: bool,
    bytes: u64,
    time: Duration,
    latency: Option<u64>,
    active: usize,
) {
    if bytes < 1 << 20 || time < Duration::from_millis(50) {
        return;
    }
    let rate = ((bytes as f64 / time.as_secs_f64()) * active.max(1) as f64) as u64;
    let route = route();
    let mut history = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    history.retain(|s| s.at.elapsed() < TTL && s.route == route);
    let smooth = |a: u64, b: u64| a.saturating_mul(3).saturating_add(b) / 4;
    if let Some(s) = history
        .iter_mut()
        .find(|s| s.provider == provider && s.upload == upload)
    {
        s.rate = smooth(s.rate, rate);
        if let Some(us) = latency {
            s.latency = smooth(s.latency, us);
        }
        s.at = Instant::now();
    } else {
        history.push(Sample {
            route,
            provider,
            upload,
            rate,
            latency: latency.unwrap_or(150_000),
            at: Instant::now(),
        });
    }
}
/// Sample at scheduling boundaries, never per chunk (route lookup is a syscall).
pub(crate) fn upload_history(kind: ProviderKind, slots: usize) -> Option<Profile> {
    let current = route();
    let measured = HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|s| s.provider == kind && s.upload && s.route == current && s.at.elapsed() < TTL)
        .map(|s| Profile::measured(s.rate, s.latency));
    let mut profile = measured.or_else(|| {
        let cache = UP.try_lock().ok()?;
        let entry = cache.as_ref()?;
        (entry.route == current && entry.at.elapsed() < TTL).then_some(entry.profile)?
    })?;
    profile.slots = slots.max(1);
    Some(profile)
}

#[cfg(test)]
#[test]
fn upload_target_respects_latency_and_hard_credit() {
    let mut p = Profile {
        bytes_per_sec: 32 << 20,
        latency_us: 100_000,
        slots: 4,
    };
    assert_eq!(p.pack_target(512 << 20), 64 << 20);
    p.latency_us = 2_000_000;
    assert_eq!(p.pack_target(512 << 20), 192 << 20);
    assert_eq!(p.pack_target(7), 7);
    p.bytes_per_sec = u64::MAX;
    assert_eq!(p.pack_target(128 << 20), 128 << 20);
}

struct Cached {
    at: Instant,
    route: Option<std::net::IpAddr>,
    profile: Option<Profile>,
}
type Cache = tokio::sync::Mutex<Option<Cached>>;
static UP: Cache = Cache::const_new(None);
static DOWN: Cache = Cache::const_new(None);

pub async fn prepare(
    kind: ProviderKind,
    upload: bool,
    bytes: u64,
    limiter: &AdaptiveConcurrency,
) -> Option<Profile> {
    if kind == ProviderKind::Local || bytes < 16 << 20 {
        return None;
    }
    let route = route();
    let history = HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|s| {
            s.provider == kind && s.upload == upload && s.route == route && s.at.elapsed() < TTL
        })
        .map(|s| Profile::measured(s.rate, s.latency));
    let mut profile = if let Some(p) = history {
        p
    } else {
        let mut cache = if upload {
            UP.lock().await
        } else {
            DOWN.lock().await
        };
        if cache.as_ref().is_none_or(|entry| {
            entry.route != route
                || entry.at.elapsed()
                    >= if entry.profile.is_some() {
                        TTL
                    } else {
                        Duration::from_secs(60)
                    }
        }) {
            let measured = if cfg!(test) {
                None
            } else {
                probe(upload, bytes).await
            };
            *cache = Some(Cached {
                at: Instant::now(),
                route,
                profile: measured,
            });
        }
        cache.as_ref()?.profile?
    };
    limiter.seed(profile.initial_slots(&ProviderCapabilities::for_provider(kind), upload));
    profile.slots = limiter.current();
    Some(profile)
}

async fn probe(upload: bool, bytes: u64) -> Option<Profile> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut last: Option<Profile> = None;
    for n in [65536, 1 << 20, 4 << 20, 16 << 20, 32 << 20] {
        if n as u64 > bytes / 16 {
            break;
        }
        let Ok(Some((rate, us))) = tokio::time::timeout_at(deadline, sample(upload, n)).await
        else {
            break;
        };
        let p = Profile::measured(rate, us);
        let stable = last.is_some_and(|prev| prev.bytes_per_sec.abs_diff(rate) < rate / 5);
        last = Some(p);
        if n >= 1 << 20 && (stable || rate < 1_250_000) {
            break;
        }
    }
    last
}

async fn sample(upload: bool, n: usize) -> Option<(u64, u64)> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let (curl, null) = if cfg!(windows) {
        (r"C:\Windows\System32\curl.exe", "NUL")
    } else {
        ("/usr/bin/curl", "/dev/null")
    };
    let mut cmd = tokio::process::Command::new(curl);
    cmd.env_clear().kill_on_drop(true).args(["-q","--silent","--fail","--max-time","2","--max-filesize","33554432","--output",null,
        "--write-out","%{http_code} %{size_download} %{size_upload} %{time_pretransfer} %{time_starttransfer} %{time_total}"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    if upload {
        cmd.stdin(Stdio::piped()).args([
            "--data-binary",
            "@-",
            "https://speed.cloudflare.com/__up",
        ]);
    } else {
        cmd.arg(format!("https://speed.cloudflare.com/__down?bytes={n}"));
    }
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        for _ in 0..n / 65536 {
            stdin.write_all(&[0; 65536]).await.ok()?;
        }
    }
    let out = child.wait_with_output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    parse(&out.stdout, upload, n)
}
fn parse(bytes: &[u8], upload: bool, n: usize) -> Option<(u64, u64)> {
    let fields: Vec<_> = std::str::from_utf8(bytes)
        .ok()?
        .split_whitespace()
        .collect();
    if fields.len() != 6
        || fields[0] != "200"
        || fields[if upload { 2 } else { 1 }].parse::<usize>().ok()? != n
    {
        return None;
    }
    let first = fields[4].parse::<f64>().ok()?;
    let start = fields[3].parse::<f64>().ok()?;
    let time = fields[5].parse::<f64>().ok()? - if upload { start } else { first };
    if !time.is_finite() || time <= 0.0 || !first.is_finite() || first < 0.0 {
        return None;
    }
    Some(((n as f64 / time) as u64, (first * 1e6) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_bootstrap_uses_directional_preferences_only_with_headroom() {
        let mut caps = ProviderCapabilities::for_provider(ProviderKind::FastStore);
        let fast = Profile::measured(100_000_000, 100);
        caps.preferred_download_concurrency = 10;
        assert_eq!(fast.initial_slots(&caps, true), 16);
        assert_eq!(fast.initial_slots(&caps, false), 10);
        assert_eq!(
            Profile::measured(1_000_000, 100).initial_slots(&caps, true),
            1
        );
        assert_eq!(
            fast.initial_slots(
                &ProviderCapabilities::for_provider(ProviderKind::GoogleDrive),
                true
            ),
            8
        );
        assert_eq!(
            fast.initial_slots(&ProviderCapabilities::for_provider(ProviderKind::Box), true),
            8
        );
    }

    #[test]
    fn pack_policy_respects_credit_and_multipart_boundary() {
        let caps = ProviderCapabilities::for_provider(ProviderKind::FastStore);
        let mut p = Profile::measured(100_000_000, 100);
        p.slots = 16;
        assert_eq!(p.provider_pack_target(160 << 20, Some(&caps)), 96 << 20);
        assert_eq!(p.provider_pack_target(75 << 20, Some(&caps)), 75 << 20);
        p.bytes_per_sec = 256 << 20;
        assert_eq!(p.provider_pack_target(160 << 20, Some(&caps)), 144 << 20);
    }

    #[test]
    fn weighted_parts_follow_the_backend_cutoff() {
        let p = Profile::measured(100_000_000, 100);
        for kind in [
            ProviderKind::AmazonS3,
            ProviderKind::BackblazeB2,
            ProviderKind::CloudflareR2,
            ProviderKind::FastStore,
            ProviderKind::AzureBlob,
        ] {
            let caps = ProviderCapabilities::for_provider(kind);
            let cutoff = caps.multipart_cutoff.unwrap();
            let args =
                noland_rclone_adapter::TransferProfile::for_provider(kind, kind.backend_type())
                    .unwrap()
                    .rclone_backend_args;
            assert_eq!(p.upload_parts(&caps, &args, cutoff - 1), 1);
            assert!(p.upload_parts(&caps, &args, cutoff + 1) > 1);
            assert_eq!(
                Profile { slots: 1, ..p }.upload_parts(&caps, &args, cutoff + 1),
                1
            );
        }
    }
    #[tokio::test]
    async fn provider_history_is_directional_and_never_raises_admission() {
        let kind = ProviderKind::Wasabi;
        observe(kind, true, 64 << 20, Duration::from_secs(1), None, 1);
        observe(kind, false, 1 << 20, Duration::from_secs(1), Some(42), 1);
        let up = AdaptiveConcurrency::new(4, 1, 4);
        let down = AdaptiveConcurrency::new(4, 1, 4);
        assert_eq!(prepare(kind, true, 128 << 20, &up).await.unwrap().slots, 4);
        let profile = prepare(kind, false, 128 << 20, &down).await.unwrap();
        assert_eq!((profile.slots, profile.latency_us), (1, 42));
        assert!(prepare(kind, true, 1024, &up).await.is_none());
    }
    #[test]
    fn faststore_multipart_respects_measured_slots_and_pack_cutoff() {
        let kind = ProviderKind::FastStore;
        let mut args = noland_rclone_adapter::TransferProfile::for_provider(kind, "s3")
            .unwrap()
            .rclone_backend_args;
        let profile = Profile::measured(100_000_000, 100);
        let caps = ProviderCapabilities::for_provider(kind);
        assert_eq!(profile.upload_parts(&caps, &args, 112 << 20), 1);
        assert_eq!(profile.upload_parts(&caps, &args, 160 << 20), 4);
        Profile::tune_upload(Some(profile), &mut args, 2);
        assert!(args
            .windows(2)
            .any(|a| a == ["--s3-upload-concurrency", "2"]));
        assert!(args.windows(2).any(|a| a == ["--s3-chunk-size", "16M"]));
    }

    #[test]
    fn directional_samples_and_provider_caps() {
        let output = b"200 1000 2000 0.1 0.2 0.3";
        assert_eq!(parse(output, false, 1000).unwrap().0, 10000);
        assert_eq!(parse(output, true, 2000).unwrap().0, 10000);
        assert!(parse(output, false, 999).is_none());
        let p = Profile::measured(200_000_000, 100);
        let mut args = ["--s3-chunk-size", "32M", "--s3-upload-concurrency", "2"].map(String::from);
        let caps = ProviderCapabilities::for_provider(ProviderKind::CloudflareR2);
        assert_eq!(p.upload_parts(&caps, &args, 256 << 20), 2);
        Profile::tune_upload(None, &mut args, 1);
        assert_eq!(args[1], "32M");
        assert_eq!(args[3], "1");
        let limiter = AdaptiveConcurrency::new(6, 1, 6);
        limiter.seed(2);
        limiter.seed(5);
        assert_eq!(limiter.current(), 2);
    }
}
