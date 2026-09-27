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
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(output).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata().await?.permissions().mode() & 0o077 != 0 {
            bail!("receiver_archive_permissions");
        }
    }
    let mut archived_bytes = file.metadata().await?.len();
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
        if header[0] != b'$' || header[1] > 1 || !(12..=MAX_RTP).contains(&len) {
            bail!("receiver_invalid_frame");
        }
        let mut packet = vec![0u8; len];
        timeout(Duration::from_secs(10), source.read_exact(&mut packet))
            .await
            .context("receiver_media_timeout")??;
        if packet[0] >> 6 != 2 {
            bail!("receiver_invalid_rtp_version");
        }
        if archived_bytes
            .checked_add((4 + len) as u64)
            .is_none_or(|next| next > max_archive_bytes)
        {
            bail!("receiver_archive_limit");
        }
        file.write_all(&header).await?;
        file.write_all(&packet).await?;
        archived_bytes += (4 + len) as u64;
        ack.write_all(&[0x06]).await?;
        count += 1;
    }
    file.sync_all().await?;
    Ok(count)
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
    let listener = TcpListener::bind(bind).await?;
    loop {
        let (socket, _) = listener.accept().await?;
        let tls = match timeout(Duration::from_secs(10), acceptor.accept(socket)).await {
            Ok(Ok(stream)) => stream,
            _ => continue,
        };
        let (mut reader, mut writer) = tokio::io::split(tls);
        if let Err(error) =
            receive_packets_with_ack(&mut reader, &mut writer, output, max_archive_bytes).await
        {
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
