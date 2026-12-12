//! A bounded mTLS receiver for the vision worker's interleaved RTP stream.
//! The archive preserves framing; it is not an RTSP server or an NVR decoder.
use anyhow::{bail, Context, Result};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::{
    fs::OpenOptions,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};
use tokio_rustls::{
    rustls::{
        server::AllowAnyAuthenticatedClient, Certificate, PrivateKey, RootCertStore, ServerConfig,
    },
    TlsAcceptor,
};

const MAX_RTP: usize = 64 * 1024;
const DEFAULT_ARCHIVE_LIMIT: u64 = 1024 * 1024 * 1024;

pub async fn receive_packets<R: AsyncRead + Unpin>(source: &mut R, output: &Path) -> Result<u64> {
    receive_packets_with_ack(
        source,
        &mut tokio::io::sink(),
        output,
        DEFAULT_ARCHIVE_LIMIT,
    )
    .await
}

pub async fn receive_packets_with_ack<R: AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(
    source: &mut R,
    ack: &mut W,
    output: &Path,
    max_archive_bytes: u64,
) -> Result<u64> {
    let mut archive = Archive::open(output, max_archive_bytes).await?;
    archive.receive(source, ack).await
}

struct Archive {
    file: tokio::fs::File,
    // Retain the locking descriptor until the archive is closed.
    _lock: std::fs::File,
    archived_bytes: u64,
    limit: u64,
    dirty: bool,
}

impl Archive {
    async fn open(output: &Path, max_archive_bytes: u64) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).read(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(output).await?;
        // A process-wide mutex cannot protect separate receiver processes. Hold an
        // OS file lock for the whole session, including recovery and limit checks.
        let archive_lock = file.try_clone().await?.into_std().await;
        archive_lock.try_lock().context("receiver_archive_busy")?;
        if !file.metadata().await?.is_file() {
            bail!("receiver_archive_not_regular");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata().await?.permissions().mode() & 0o077 != 0 {
                bail!("receiver_archive_permissions");
            }
        }
        let archived_bytes = recover_archive(&mut file, max_archive_bytes).await?;
        // A newly created archive also needs its directory entry persisted before
        // any durable ACK. File sync alone does not guarantee that after a crash.
        #[cfg(unix)]
        {
            let parent = output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            tokio::fs::File::open(parent).await?.sync_all().await?;
        }
        Ok(Self {
            file,
            _lock: archive_lock,
            archived_bytes,
            limit: max_archive_bytes,
            dirty: false,
        })
    }

    async fn receive<R: AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(
        &mut self,
        source: &mut R,
        ack: &mut W,
    ) -> Result<u64> {
        if self.dirty {
            use tokio::io::AsyncSeekExt;
            self.file.seek(std::io::SeekFrom::Start(0)).await?;
            self.archived_bytes = recover_archive(&mut self.file, self.limit).await?;
            self.dirty = false;
        }
        let mut count = 0;
        loop {
            let mut header = [0u8; 4];
            match timeout(Duration::from_secs(10), source.read(&mut header[..1])).await {
                Ok(Ok(0)) if count > 0 => break,
                Ok(Ok(0)) => bail!("receiver_empty_stream"),
                Ok(Err(error)) => return Err(error).context("receiver_stream_ended"),
                Err(_) => bail!("receiver_media_timeout"),
                Ok(Ok(_)) => {}
            }
            timeout(Duration::from_secs(10), source.read_exact(&mut header[1..]))
                .await
                .context("receiver_media_timeout")??;
            let len = u16::from_be_bytes([header[2], header[3]]) as usize;
            if header[0] != b'$' || header[1] != 0 || !(12..=MAX_RTP).contains(&len) {
                bail!("receiver_invalid_frame");
            }
            let mut packet = vec![0u8; len];
            timeout(Duration::from_secs(10), source.read_exact(&mut packet))
                .await
                .context("receiver_media_timeout")??;
            crate::rtp::validate(&packet).context("receiver_invalid_rtp")?;
            if self
                .archived_bytes
                .checked_add((4 + len) as u64)
                .is_none_or(|next| next > self.limit)
            {
                bail!("receiver_archive_limit");
            }
            self.dirty = true;
            self.file.write_all(&header).await?;
            self.file.write_all(&packet).await?;
            self.archived_bytes += (4 + len) as u64;
            // ACK means the complete frame reached durable storage, not merely
            // Tokio's file buffer. Failure leaves the sender uncertain; replay may
            // duplicate a frame, so this protocol does not promise exactly-once.
            self.file
                .sync_data()
                .await
                .context("receiver_archive_sync")?;
            self.dirty = false;
            timeout(Duration::from_secs(2), async {
                ack.write_all(&[0x06]).await?;
                ack.flush().await
            })
            .await
            .context("receiver_ack_timeout")??;
            count += 1;
        }
        self.file.sync_all().await?;
        Ok(count)
    }
}

/// Restore framing after a process dies mid-write. Only an incomplete final
/// frame is discarded; malformed complete frames fail closed for inspection.
async fn recover_archive(file: &mut tokio::fs::File, limit: u64) -> Result<u64> {
    let size = file.metadata().await?.len();
    if size > limit {
        bail!("receiver_archive_limit");
    }
    let mut complete = 0;
    while complete < size {
        let mut header = [0; 4];
        if size - complete < 4 {
            break;
        }
        file.read_exact(&mut header).await?;
        let len = u16::from_be_bytes([header[2], header[3]]) as usize;
        if header[0] != b'$' || header[1] > 1 || !(12..=MAX_RTP).contains(&len) {
            bail!("receiver_archive_corrupt");
        }
        if size - complete < (4 + len) as u64 {
            break;
        }
        let mut packet = vec![0; len];
        file.read_exact(&mut packet).await?;
        if header[1] == 0 {
            crate::rtp::validate(&packet).context("receiver_archive_corrupt")?;
        } else {
            // Earlier versions forwarded RTCP as media. Preserve valid legacy
            // control frames while requiring all new ingress to be RTP.
            crate::rtp::validate_control(&packet).context("receiver_archive_corrupt")?;
        }
        complete += (4 + len) as u64;
    }
    if complete != size {
        file.set_len(complete).await?;
        file.sync_all().await?;
    }
    Ok(complete)
}

pub async fn serve(
    bind: &str,
    cert: &Path,
    key: &Path,
    client_ca: &Path,
    output: &Path,
) -> Result<()> {
    let certs = rustls_pemfile::certs(&mut &*fs::read(cert)?)
        .context("invalid_server_cert")?
        .into_iter()
        .map(Certificate)
        .collect();
    let key = rustls_pemfile::pkcs8_private_keys(&mut &*fs::read(key)?)
        .context("invalid_server_key")?
        .into_iter()
        .next()
        .map(PrivateKey)
        .context("server_key_missing")?;
    let mut roots = RootCertStore::empty();
    for certificate in
        rustls_pemfile::certs(&mut &*fs::read(client_ca)?).context("invalid_client_ca")?
    {
        roots.add(&Certificate(certificate))?;
    }
    if roots.is_empty() {
        bail!("client_ca_empty");
    }
    let config = ServerConfig::builder()
        .with_safe_defaults()
        .with_client_cert_verifier(AllowAnyAuthenticatedClient::new(roots))
        .with_single_cert(certs, key)?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let max_archive_bytes = std::env::var("VISION_RECEIVER_MAX_BYTES")
        .ok()
        .map(|value| value.parse::<u64>())
        .transpose()?
        .unwrap_or(DEFAULT_ARCHIVE_LIMIT);
    if max_archive_bytes < 16 {
        bail!("receiver_archive_limit_too_small");
    }
    // Validate/recover once before accepting clients. Large archives must not
    // consume the sender's per-packet ACK deadline on every reconnect.
    let mut archive = Archive::open(output, max_archive_bytes).await?;
    let listener = TcpListener::bind(bind).await?;
    loop {
        let (socket, _) = listener.accept().await?;
        let tls = match timeout(Duration::from_secs(10), acceptor.accept(socket)).await {
            Ok(Ok(stream)) => stream,
            _ => continue,
        };
        let (mut reader, mut writer) = tokio::io::split(tls);
        if let Err(error) = archive.receive(&mut reader, &mut writer).await {
            log::warn!("receiver session failed: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn archives_valid_packet_and_rejects_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("packets.bin");
        let mut frame = vec![b'$', 0, 0, 12];
        frame.extend_from_slice(&[0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        let mut source = &frame[..];
        assert_eq!(receive_packets(&mut source, &output).await.unwrap(), 1);
        assert_eq!(tokio::fs::read(&output).await.unwrap(), frame);
        let (mut ack_writer, mut ack_reader) = tokio::io::duplex(8);
        let mut source = &frame[..];
        assert_eq!(
            receive_packets_with_ack(&mut source, &mut ack_writer, &output, 64)
                .await
                .unwrap(),
            1
        );
        let mut ack = [0u8; 1];
        ack_reader.read_exact(&mut ack).await.unwrap();
        assert_eq!(ack, [0x06]);
        let mut source = &frame[..];
        assert!(
            receive_packets_with_ack(&mut source, &mut tokio::io::sink(), &output, 32)
                .await
                .is_err()
        );
        let mut bad = &b"$\x00\x00\x0c\x40\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"[..];
        assert!(receive_packets(&mut bad, &output).await.is_err());
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn frame() -> Vec<u8> {
        vec![b'$', 0, 0, 12, 0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]
    }

    async fn write_private(path: &Path, bytes: &[u8]) {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(path).await.unwrap();
        file.write_all(bytes).await.unwrap();
        file.sync_all().await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_tail_is_repaired_before_append() {
        let dir = tempfile::tempdir().unwrap();
        let packet = frame();
        for tail_length in 1..packet.len() {
            let path = dir.path().join(format!("tail-{tail_length}"));
            let mut prior = packet.clone();
            prior.extend_from_slice(&packet[..tail_length]);
            write_private(&path, &prior).await;
            let mut source = &packet[..];
            assert_eq!(receive_packets(&mut source, &path).await.unwrap(), 1);
            assert_eq!(tokio::fs::read(path).await.unwrap(), packet.repeat(2));
        }
    }

    #[tokio::test]
    async fn complete_corruption_is_preserved_and_not_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive");
        let mut corrupt = frame();
        corrupt[4] = 0x81;
        write_private(&path, &corrupt).await;
        let packet = frame();
        let mut source = &packet[..];
        let mut ack = Vec::new();
        assert!(receive_packets_with_ack(&mut source, &mut ack, &path, 64)
            .await
            .is_err());
        assert!(ack.is_empty());
        assert_eq!(tokio::fs::read(path).await.unwrap(), corrupt);
    }

    #[tokio::test]
    async fn simultaneous_archive_writer_is_fenced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive");
        write_private(&path, &[]).await;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        held.try_lock().unwrap();
        let packet = frame();
        let mut source = &packet[..];
        let error = receive_packets(&mut source, &path).await.unwrap_err();
        assert_eq!(error.to_string(), "receiver_archive_busy");
        assert!(tokio::fs::read(&path).await.unwrap().is_empty());
        drop(held);
        assert_eq!(receive_packets(&mut source, &path).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn blocked_ack_times_out_after_persisting_the_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive");
        let packet = frame();
        let mut source = &packet[..];
        let (mut ack, _reader) = tokio::io::duplex(1);
        ack.write_all(&[0]).await.unwrap();
        let error = receive_packets_with_ack(&mut source, &mut ack, &path, 64)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "receiver_ack_timeout");
        assert_eq!(tokio::fs::read(&path).await.unwrap(), packet);
        // A failed ACK must release the file lock so another session can resume.
        let packet = frame();
        let mut source = &packet[..];
        assert_eq!(receive_packets(&mut source, &path).await.unwrap(), 1);
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[tokio::test]
    async fn persistent_archive_shares_limits_and_lock_across_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive");
        let packet = [b'$', 0, 0, 12, 0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];
        let mut archive = Archive::open(&path, 32).await.unwrap();
        for _ in 0..2 {
            let mut source = &packet[..];
            assert_eq!(
                archive
                    .receive(&mut source, &mut tokio::io::sink())
                    .await
                    .unwrap(),
                1
            );
        }
        let mut source = &packet[..];
        assert_eq!(
            archive
                .receive(&mut source, &mut tokio::io::sink())
                .await
                .unwrap_err()
                .to_string(),
            "receiver_archive_limit"
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), packet.repeat(2));
        assert!(Archive::open(&path, 64).await.is_err());
        drop(archive);
        assert!(Archive::open(&path, 64).await.is_ok());
    }
}
