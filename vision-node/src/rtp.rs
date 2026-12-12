//! Structural RTP validation shared by ingress and the archive receiver.
//! See RFC 3550 sections 5.1 and 5.3.1. Payload decoding is out of scope.
use anyhow::{bail, Result};

pub(crate) fn validate(packet: &[u8]) -> Result<()> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        bail!("invalid_rtp_header");
    }
    let mut header_len = 12 + usize::from(packet[0] & 0x0f) * 4;
    if packet.len() < header_len {
        bail!("truncated_rtp_csrc");
    }
    if packet[0] & 0x10 != 0 {
        if packet.len() < header_len + 4 {
            bail!("truncated_rtp_extension");
        }
        let words = u16::from_be_bytes([packet[header_len + 2], packet[header_len + 3]]);
        header_len += 4 + usize::from(words) * 4;
        if packet.len() < header_len {
            bail!("truncated_rtp_extension");
        }
    }
    if packet[0] & 0x20 != 0 {
        let padding = usize::from(*packet.last().unwrap());
        if padding == 0 || padding > packet.len() - header_len {
            bail!("invalid_rtp_padding");
        }
    }
    Ok(())
}

/// Validate RTCP envelope lengths so control packets can be skipped safely.
/// This does not interpret reports or assert full compound RTCP semantics.
pub(crate) fn validate_control(mut packet: &[u8]) -> Result<()> {
    if packet.is_empty() {
        bail!("empty_rtcp_packet");
    }
    while !packet.is_empty() {
        if packet.len() < 4 || packet[0] >> 6 != 2 || !(192..=223).contains(&packet[1]) {
            bail!("invalid_rtcp_header");
        }
        let len = (usize::from(u16::from_be_bytes([packet[2], packet[3]])) + 1) * 4;
        if len > packet.len() {
            bail!("truncated_rtcp_packet");
        }
        if packet[0] & 0x20 != 0 {
            let padding = usize::from(packet[len - 1]);
            if len != packet.len() || padding == 0 || padding > len - 4 {
                bail!("invalid_rtcp_padding");
            }
        }
        packet = &packet[len..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_csrc_extensions_and_padding_boundaries() {
        let base = [0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];
        assert!(validate(&base).is_ok());
        let mut packet = base.to_vec();
        packet[0] = 0x81;
        assert!(validate(&packet).is_err());
        packet.extend_from_slice(&[0, 0, 0, 2]);
        assert!(validate(&packet).is_ok());
        packet[0] = 0x91;
        assert!(validate(&packet).is_err());
        packet.extend_from_slice(&[0xbe, 0xde, 0, 1]);
        assert!(validate(&packet).is_err());
        packet.extend_from_slice(&[0, 0, 0, 0]);
        assert!(validate(&packet).is_ok());
        packet[0] = 0xb1;
        assert!(validate(&packet).is_err());
        packet.extend_from_slice(&[0, 0, 0, 4]);
        assert!(validate(&packet).is_ok());
        *packet.last_mut().unwrap() = 5;
        assert!(validate(&packet).is_err());
    }

    #[test]
    fn validates_control_envelopes_without_treating_them_as_media() {
        assert!(validate_control(&[0x80, 201, 0, 1, 0, 0, 0, 1]).is_ok());
        assert!(validate_control(&[0x80, 201, 0, 2, 0, 0, 0, 1]).is_err());
        assert!(validate_control(&[0x80, 96, 0, 1, 0, 0, 0, 1]).is_err());
        assert!(validate_control(&[]).is_err());
    }
}
