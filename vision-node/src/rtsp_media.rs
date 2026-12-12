//! RTSP 1.0 over TCP with interleaved RTP. The downstream mTLS socket carries
//! each validated interleaved packet unchanged; it is a framed packet sink.
use anyhow::{bail, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};
use url::Url;

const MAX_HEADER: usize = 16 * 1024;
const MAX_SDP: usize = 64 * 1024;
const MAX_PACKET: usize = 64 * 1024;

pub struct Session {
    stream: TcpStream,
    pending: Vec<u8>,
}

/// One packet is validated before a bounded downstream write. The caller
/// records readiness only after this returns successfully.
pub enum ForwardError {
    Camera(anyhow::Error),
    Downstream(anyhow::Error),
}

pub async fn forward_one<W: tokio::io::AsyncWrite + Unpin>(
    session: &mut Session,
    sink: &mut W,
) -> std::result::Result<(), ForwardError> {
    let packet = session.next_packet().await.map_err(ForwardError::Camera)?;
    timeout(Duration::from_secs(2), sink.write_all(&packet))
        .await
        .map_err(|_| ForwardError::Downstream(anyhow::anyhow!("downstream_backpressure")))?
        .map_err(|_| ForwardError::Downstream(anyhow::anyhow!("downstream_unavailable")))?;
    Ok(())
}

/// The receiver acknowledges each framed packet after accepting it. This is
/// stronger than a successful TLS socket write, which may only reach a buffer.
pub async fn forward_one_with_ack<W: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    session: &mut Session,
    sink: &mut W,
) -> std::result::Result<(), ForwardError> {
    forward_one(session, sink).await?;
    let mut ack = [0u8; 1];
    timeout(Duration::from_secs(2), sink.read_exact(&mut ack))
        .await
        .map_err(|_| ForwardError::Downstream(anyhow::anyhow!("downstream_ack_timeout")))?
        .map_err(|_| ForwardError::Downstream(anyhow::anyhow!("downstream_ack_failed")))?;
    if ack[0] != 0x06 {
        return Err(ForwardError::Downstream(anyhow::anyhow!(
            "downstream_bad_ack"
        )));
    }
    Ok(())
}

impl Session {
    pub async fn connect(url: &str) -> Result<Self> {
        timeout(Duration::from_secs(15), Self::connect_inner(url))
            .await
            .context("camera_setup_timeout")?
    }

    async fn connect_inner(url: &str) -> Result<Self> {
        let (host, port, uri) = parse_url(url)?;
        let stream = timeout(
            Duration::from_secs(5),
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        .context("camera_connect_timeout")?
        .context("camera_unreachable")?;
        let mut session = Self {
            stream,
            pending: Vec::new(),
        };
        let (describe, describe_headers) = session
            .request_with_headers(
                "DESCRIBE",
                &uri,
                1,
                &["Accept: application/sdp".to_string()],
            )
            .await?;
        let sdp = String::from_utf8(describe).context("invalid_sdp")?;
        let (track_uri, play_uri) = control_uris(&uri, &describe_headers, &sdp)?;
        let (_, headers) = session
            .request_with_headers(
                "SETUP",
                &track_uri,
                2,
                &["Transport: RTP/AVP/TCP;unicast;interleaved=0-1".to_string()],
            )
            .await?;
        validate_transport(
            single_header(&headers, "transport")?.context("rtsp_transport_mismatch")?,
        )?;
        let session_id = single_header(&headers, "session")?
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .context("rtsp_missing_session")?;
        if !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"$-_.+".contains(&b))
        {
            bail!("invalid_rtsp_session");
        }
        session
            .request("PLAY", &play_uri, 3, &[format!("Session: {session_id}")])
            .await?;
        Ok(session)
    }

    async fn request(
        &mut self,
        method: &str,
        uri: &str,
        cseq: u32,
        extra: &[String],
    ) -> Result<Vec<u8>> {
        self.request_with_headers(method, uri, cseq, extra)
            .await
            .map(|v| v.0)
    }

    async fn request_with_headers(
        &mut self,
        method: &str,
        uri: &str,
        cseq: u32,
        extra: &[String],
    ) -> Result<(Vec<u8>, String)> {
        let mut request =
            format!("{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: apex-kinetic/1\r\n");
        for header in extra {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        timeout(
            Duration::from_secs(5),
            self.stream.write_all(request.as_bytes()),
        )
        .await
        .context("rtsp_write_timeout")?
        .context("rtsp_write_failed")?;
        let header_end = loop {
            if let Some(pos) = self.pending.windows(4).position(|w| w == b"\r\n\r\n") {
                if pos + 4 > MAX_HEADER {
                    bail!("rtsp_header_too_large");
                }
                break pos + 4;
            }
            if self.pending.len() >= MAX_HEADER {
                bail!("rtsp_header_too_large");
            }
            self.read_more().await?;
        };
        let headers = String::from_utf8(self.pending[..header_end].to_vec())
            .context("invalid_rtsp_header")?;
        let mut lines = headers.lines();
        let status = lines.next().context("missing_rtsp_status")?;
        let code = status
            .split_whitespace()
            .nth(1)
            .context("invalid_rtsp_status")?;
        if !status.starts_with("RTSP/1.0 ") {
            bail!("invalid_rtsp_status");
        }
        if code == "401" || code == "403" {
            bail!("camera_authentication_failed");
        }
        if code != "200" {
            bail!("rtsp_negotiation_failed");
        }
        if single_header(&headers, "cseq")? != Some(cseq.to_string().as_str()) {
            bail!("rtsp_cseq_mismatch");
        }
        let content_len = match single_header(&headers, "content-length")? {
            None => 0,
            Some(value) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => value
                .parse::<usize>()
                .context("invalid_rtsp_content_length")?,
            Some(_) => bail!("invalid_rtsp_content_length"),
        };
        if content_len > MAX_SDP {
            bail!("rtsp_body_too_large");
        }
        while self.pending.len() < header_end + content_len {
            self.read_more().await?;
        }
        let body = self.pending[header_end..header_end + content_len].to_vec();
        self.pending.drain(..header_end + content_len);
        Ok((body, headers))
    }

    async fn read_more(&mut self) -> Result<()> {
        let mut bytes = [0u8; 4096];
        let n = timeout(Duration::from_secs(5), self.stream.read(&mut bytes))
            .await
            .context("camera_media_timeout")?
            .context("camera_read_failed")?;
        if n == 0 {
            bail!("camera_disconnected");
        }
        self.pending.extend_from_slice(&bytes[..n]);
        if self.pending.len() > MAX_SDP + MAX_HEADER + MAX_PACKET {
            bail!("camera_buffer_limit");
        }
        Ok(())
    }

    pub async fn next_packet(&mut self) -> Result<Vec<u8>> {
        // One deadline covers the entire frame and all interleaved control
        // traffic. A trickling camera cannot reset the media watchdog per read.
        timeout(Duration::from_secs(5), self.next_media_packet())
            .await
            .context("camera_media_timeout")?
    }

    async fn next_media_packet(&mut self) -> Result<Vec<u8>> {
        for _ in 0..64 {
            while self.pending.len() < 4 {
                self.read_more().await?;
            }
            if self.pending[0] != b'$' || self.pending[1] > 1 {
                bail!("malformed_interleaved_media");
            }
            let len = u16::from_be_bytes([self.pending[2], self.pending[3]]) as usize;
            if !(4..=MAX_PACKET).contains(&len) {
                bail!("invalid_interleaved_length");
            }
            while self.pending.len() < 4 + len {
                self.read_more().await?;
            }
            let packet = self.pending.drain(..4 + len).collect::<Vec<_>>();
            if packet[1] == 1 {
                crate::rtp::validate_control(&packet[4..])?;
                continue;
            }
            crate::rtp::validate(&packet[4..])?;
            return Ok(packet);
        }
        bail!("camera_control_limit")
    }
}

// Response fields are case insensitive, but duplicates cannot silently choose
// different framing/session values at different parsing layers.
fn single_header<'a>(headers: &'a str, name: &str) -> Result<Option<&'a str>> {
    let mut result = None;
    for line in headers.lines().skip(1).filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').context("invalid_rtsp_header")?;
        if key.eq_ignore_ascii_case(name) {
            if result.is_some() {
                bail!("duplicate_rtsp_header");
            }
            result = Some(value.trim());
        }
    }
    Ok(result)
}

fn validate_transport(value: &str) -> Result<()> {
    let mut parts = value.split(';').map(str::trim);
    if parts.next() != Some("RTP/AVP/TCP") {
        bail!("rtsp_transport_mismatch");
    }
    let mut channels = None;
    for part in parts {
        if let Some((name, value)) = part.split_once('=') {
            if name.eq_ignore_ascii_case("interleaved") && channels.replace(value).is_some() {
                bail!("rtsp_transport_mismatch");
            }
        }
    }
    if channels != Some("0-1") {
        bail!("rtsp_transport_mismatch");
    }
    Ok(())
}

fn control_uris(request_uri: &str, headers: &str, sdp: &str) -> Result<(String, String)> {
    let request = Url::parse(request_uri).context("invalid_rtsp_url")?;
    let resolve = |base: &Url, value: &str| -> Result<Url> {
        if value
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            bail!("invalid_rtsp_control_uri");
        }
        let uri = base
            .join(if value == "*" { "" } else { value })
            .context("invalid_rtsp_control_uri")?;
        // This implementation owns one TCP connection; cross-origin SDP needs
        // a separate authenticated session and is deliberately unsupported.
        if uri.scheme() != "rtsp"
            || !uri.username().is_empty()
            || uri.password().is_some()
            || uri.fragment().is_some()
            || uri.host_str().map(str::to_ascii_lowercase)
                != request.host_str().map(str::to_ascii_lowercase)
            || uri.port().unwrap_or(554) != request.port().unwrap_or(554)
        {
            bail!("unsupported_rtsp_control_origin");
        }
        Ok(uri)
    };
    let base = match single_header(headers, "content-base")?
        .or(single_header(headers, "content-location")?)
    {
        Some(value) => resolve(&request, value)?,
        None => request.clone(),
    };
    let mut aggregate = None;
    let mut media = Vec::new();
    for line in sdp.lines() {
        if let Some(description) = line.strip_prefix("m=") {
            media.push((description.split_whitespace().next() == Some("video"), None));
        } else if let Some(value) = line.strip_prefix("a=control:") {
            if value.is_empty() {
                bail!("sdp_missing_track");
            }
            let target = if let Some((_, control)) = media.last_mut() {
                control
            } else {
                &mut aggregate
            };
            if target.replace(value).is_some() {
                bail!("duplicate_sdp_control");
            }
        }
    }
    let aggregate_uri = aggregate.map(|value| resolve(&base, value)).transpose()?;
    let selected = media
        .iter()
        .find(|(video, _)| *video)
        .or_else(|| media.first());
    let track = match selected {
        Some((_, Some(value))) => resolve(&base, value)?,
        Some((_, None)) if media.len() == 1 => {
            aggregate_uri.clone().context("sdp_missing_track")?
        }
        // Preserve the minimal single-control SDP accepted by older versions.
        None => aggregate_uri.clone().context("sdp_missing_track")?,
        _ => bail!("sdp_missing_track"),
    };
    let play = aggregate_uri.unwrap_or_else(|| track.clone());
    Ok((track.to_string(), play.to_string()))
}

fn parse_url(url: &str) -> Result<(String, u16, String)> {
    if url
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        bail!("invalid_rtsp_url");
    }
    let parsed = Url::parse(url).context("invalid_rtsp_url")?;
    if parsed.scheme() != "rtsp" || parsed.fragment().is_some() {
        bail!("invalid_rtsp_url");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("rtsp_credentials_unsupported");
    }
    let host = match parsed.host().context("invalid_rtsp_host")? {
        url::Host::Ipv6(address) => address.to_string(),
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Domain(host)
            if !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') =>
        {
            host.to_string()
        }
        _ => bail!("invalid_rtsp_host"),
    };
    if parsed.path().is_empty() || parsed.path() == "/" {
        bail!("rtsp_path_required");
    }
    Ok((host, parsed.port().unwrap_or(554), parsed.to_string()))
}
