use anyhow::{bail, Result};

pub fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let hex: String = s.chars().filter(|c| !matches!(c, ':' | '-' | '.')).collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid MAC address {s:?} (expected e.g. AA:BB:CC:DD:EE:FF)");
    }
    let mut mac = [0u8; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?;
    }
    Ok(mac)
}

pub fn magic_packet(mac: &[u8; 6]) -> Vec<u8> {
    let mut p = vec![0xFFu8; 6];
    for _ in 0..16 {
        p.extend_from_slice(mac);
    }
    p
}

/// Send the magic packet three times to every target.
pub async fn send(mac: &[u8; 6], targets: &[String]) -> Result<()> {
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    sock.set_broadcast(true)?;
    let pkt = magic_packet(mac);
    let mut sent = 0;
    let mut last_err = None;
    for t in targets {
        for _ in 0..3 {
            match sock.send_to(&pkt, t.as_str()).await {
                Ok(_) => sent += 1,
                Err(e) => last_err = Some(format!("{t}: {e}")),
            }
        }
    }
    if sent == 0 {
        bail!("could not send magic packet: {}", last_err.unwrap_or_default());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macs() {
        assert_eq!(
            parse_mac("aa:BB:cc:00:11:22").unwrap(),
            [0xaa, 0xbb, 0xcc, 0x00, 0x11, 0x22]
        );
        assert!(parse_mac("aa-bb-cc-00-11-22").is_ok());
        assert!(parse_mac("aa:bb:cc:00:11").is_err());
        assert!(parse_mac("aa:bb:cc:00:11:zz").is_err());
    }

    #[test]
    fn packet_layout() {
        let p = magic_packet(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xFF; 6]);
        assert_eq!(&p[96..], &[1, 2, 3, 4, 5, 6]);
    }
}
