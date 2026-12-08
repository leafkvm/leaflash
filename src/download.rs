//! Firmware download into a local cache, resumable, checked with BLAKE3.
//!
//! The cache is keyed by the image's BLAKE3 (`<hash>.<typ>`), so a link
//! that has expired does not matter: a later run gets a new link and
//! carries on from the `.part` file. A cached image is hashed again every
//! time it is used.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::report::Report;

/// Attempts at one download, resuming each time, while each makes progress.
const ATTEMPTS: usize = 20;

/// Make ring the TLS crypto provider (once).
pub fn tls_init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Deprecated only for lacking post-quantum key exchange, which
        // these downloads do not need.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    });
}

/// The firmware cache directory.
pub fn cache_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("LEAFLASH_CACHE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let base = dirs::cache_dir().ok_or_else(|| anyhow!("no cache directory on this system"))?;
    Ok(base.join("leaflash").join("firmware"))
}

/// BLAKE3 of a file, with progress.
pub fn blake3_file(path: &Path, report: &dyn Report) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let size = file.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    let mut bar = report.progress_begin(size, "checking BLAKE3");
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bar.inc(n as u64);
    }
    bar.finish();
    Ok(hasher.finalize().to_hex().to_string())
}

/// Download `url` into the cache as `<hash>.<typ>`, or use the cached copy.
/// Returns its path once its BLAKE3 is `hash`.
pub fn fetch(url: &str, hash: &str, typ: &str, report: &dyn Report) -> Result<PathBuf> {
    let dir = cache_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fetch_into(&dir, url, hash, typ, report)
}

pub fn fetch_into(
    dir: &Path,
    url: &str,
    hash: &str,
    typ: &str,
    report: &dyn Report,
) -> Result<PathBuf> {
    let hash = hash.to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{hash:?} is not a BLAKE3 hash");
    }
    let done = dir.join(format!("{hash}.{typ}"));
    let part = dir.join(format!("{hash}.{typ}.part"));
    if done.exists() {
        report.stage(&format!("Using the cached image {}", done.display()));
        if blake3_file(&done, report)? == hash {
            return Ok(done);
        }
        report.stage("The cached image is damaged; downloading it again.");
        fs::remove_file(&done)?;
    }

    tls_init();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        // A stalled transfer ends here and is resumed by the next attempt.
        .timeout_recv_body(Some(Duration::from_secs(120)))
        .user_agent(concat!("leaflash/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();

    let mut last_err = None;
    let mut stalled = 0;
    for _ in 0..ATTEMPTS {
        let before = part.metadata().map(|m| m.len()).unwrap_or(0);
        match download_once(&agent, url, &part, report) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                let after = part.metadata().map(|m| m.len()).unwrap_or(0);
                report.stage(&format!("  download interrupted at {after} bytes: {e:#}"));
                last_err = Some(e);
                if after <= before {
                    stalled += 1;
                    if stalled >= 3 {
                        break;
                    }
                } else {
                    stalled = 0;
                }
            }
        }
    }
    if let Some(e) = last_err {
        return Err(e.context(format!(
            "downloading the firmware (the partial file {} is kept; run again to resume)",
            part.display()
        )));
    }

    let got = blake3_file(&part, report)?;
    if got != hash {
        fs::remove_file(&part).ok();
        bail!("the download's BLAKE3 is {got}, the server said {hash}; it was deleted");
    }
    fs::rename(&part, &done).with_context(|| format!("renaming {}", part.display()))?;
    Ok(done)
}

/// One request: resume `part` from its current length.
fn download_once(agent: &ureq::Agent, url: &str, part: &Path, report: &dyn Report) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(false)
        .write(true)
        .read(true)
        .truncate(false)
        .open(part)
        .with_context(|| format!("opening {}", part.display()))?;
    let have = file.seek(SeekFrom::End(0))?;
    let mut req = agent.get(url);
    if have > 0 {
        req = req.header("Range", format!("bytes={have}-"));
    }
    let mut resp = req.call().map_err(|e| anyhow!("{e}"))?;
    let status = resp.status().as_u16();
    let total = match status {
        200 => {
            // The whole file, from the start.
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            content_length(&resp)
        }
        206 => {
            let (start, total) = content_range(&resp)
                .ok_or_else(|| anyhow!("a partial answer without a usable Content-Range"))?;
            if start != have {
                bail!("the server resumed at byte {start}, not {have}");
            }
            total
        }
        416 if have > 0 => return Ok(()), // nothing left to fetch
        _ => {
            let text = resp.body_mut().read_to_string().unwrap_or_default();
            bail!(
                "the download server answered {status}: {}",
                text.chars().take(200).collect::<String>().trim()
            );
        }
    };
    let start = file.stream_position()?;
    let mut bar = report.progress_begin(total.unwrap_or(0), "downloading");
    bar.inc(start);
    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        bar.inc(n as u64);
    }
    file.flush()?;
    let len = file.stream_position()?;
    if let Some(total) = total
        && len != total
    {
        bail!("the download stopped at {len} of {total} bytes");
    }
    bar.finish();
    Ok(())
}

fn content_length(resp: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    resp.headers()
        .get("content-length")?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// `Content-Range: bytes <start>-<end>/<total>` → (start, total).
fn content_range(resp: &ureq::http::Response<ureq::Body>) -> Option<(u64, Option<u64>)> {
    parse_content_range(resp.headers().get("content-range")?.to_str().ok()?)
}

fn parse_content_range(v: &str) -> Option<(u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, _) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, total.trim().parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Recorder;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn content_ranges() {
        assert_eq!(
            parse_content_range("bytes 100-199/200"),
            Some((100, Some(200)))
        );
        assert_eq!(parse_content_range("bytes 0-9/*"), Some((0, None)));
        assert_eq!(parse_content_range("items 0-9/10"), None);
    }

    /// A one-file HTTP server honouring Range, that cuts the first full
    /// answer short after `cut` bytes; it logs each request's Range.
    fn serve(data: Vec<u8>, cut: usize) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/fw.erofs", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        std::thread::spawn(move || {
            let mut first = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = v.trim().trim_end_matches('-').parse::<usize>().ok();
                    }
                }
                log2.lock().unwrap().push(format!("{range:?}"));
                let start = range.unwrap_or(0);
                let body = &data[start..];
                let head = match range {
                    Some(s) => format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        s,
                        data.len() - 1,
                        data.len()
                    ),
                    None => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    ),
                };
                let _ = stream.write_all(head.as_bytes());
                let send = if first {
                    &body[..cut.min(body.len())]
                } else {
                    body
                };
                first = false;
                let _ = stream.write_all(send);
            }
        });
        (url, log)
    }

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "leaflash-test-{name}-{}-{}",
            std::process::id(),
            fastrand::u32(..)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resumes_and_verifies() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 13) as u8).collect();
        let hash = blake3::hash(&data).to_hex().to_string();
        let (url, log) = serve(data.clone(), 100_000);
        let dir = tempdir("resume");
        let path = fetch_into(&dir, &url, &hash, "erofs", &Recorder::default()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        assert_eq!(*log.lock().unwrap(), vec!["None", "Some(100000)"]);
        // A second run uses the cache.
        let again = fetch_into(&dir, &url, &hash, "erofs", &Recorder::default()).unwrap();
        assert_eq!(again, path);
        assert_eq!(log.lock().unwrap().len(), 2);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rejects_a_wrong_hash() {
        let data = vec![1u8; 5000];
        let (url, _) = serve(data, usize::MAX);
        let dir = tempdir("hash");
        let wrong = "0".repeat(64);
        let err = fetch_into(&dir, &url, &wrong, "erofs", &Recorder::default()).unwrap_err();
        assert!(format!("{err:#}").contains("BLAKE3"));
        assert!(
            fs::read_dir(&dir).unwrap().next().is_none(),
            "the bad file was kept"
        );
        fs::remove_dir_all(dir).ok();
    }
}
