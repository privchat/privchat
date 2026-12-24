//! Trust is established exclusively from the direct socket peer.
use anyhow::{bail, ensure, Context, Result};
use ipnet::IpNet;
use msgtrans::{
    IngressAddr, IngressSource, IngressSource::*, TcpServerConfig, WebSocketServerConfig,
};
use std::net::{IpAddr, SocketAddr};
use tokio::io::{AsyncRead, AsyncReadExt};

const SIGNATURE: &[u8] = b"\r\n\r\n\0\r\nQUIT\n";

fn valid(ip: IpAddr) -> Result<IpAddr> {
    let ip = ip.to_canonical();
    ensure!(
        !ip.is_unspecified() && !ip.is_multicast(),
        "invalid address"
    );
    Ok(ip)
}
fn endpoint(s: &str) -> Result<SocketAddr> {
    ensure!(!s.contains('%'), "zone not allowed");
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Ok(SocketAddr::new(valid(ip)?, 0));
    }
    if let Some(ip) = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Ok(SocketAddr::new(valid(IpAddr::V6(ip.parse()?))?, 0));
    }
    let addr = s.parse::<SocketAddr>()?;
    ensure!(addr.port() > 0, "invalid port");
    Ok(SocketAddr::new(valid(addr.ip())?, addr.port()))
}

async fn proxy<R: AsyncRead + Unpin>(stream: &mut R, mode: &str) -> Result<IngressAddr> {
    let mut buf = [0u8; 4096];
    stream.read_exact(&mut buf[..12]).await?;
    if &buf[..12] == SIGNATURE {
        ensure!(mode != "proxy_v1", "version");
        stream.read_exact(&mut buf[12..16]).await?;
        let len = u16::from_be_bytes([buf[14], buf[15]]) as usize;
        ensure!(buf[12] == 0x21 && len <= 4080, "proxy v2 length/command");
        let size = match buf[13] {
            0x11 => 4,
            0x21 => 16,
            _ => bail!("address family"),
        };
        ensure!(len >= size * 2 + 4, "truncated address");
        stream.read_exact(&mut buf[16..16 + len]).await?;
        let data = &buf[16..16 + len];
        let parse = |b: &[u8]| -> Result<IpAddr> {
            valid(if size == 4 {
                IpAddr::from(<[u8; 4]>::try_from(b)?)
            } else {
                IpAddr::from(<[u8; 16]>::try_from(b)?)
            })
        };
        let src = parse(&data[..size])?;
        parse(&data[size..2 * size])?;
        let ports = &data[2 * size..];
        let port = u16::from_be_bytes([ports[0], ports[1]]);
        ensure!(port != 0 && ports[2..4] != [0, 0], "port");
        let mut tlvs = &ports[4..];
        while !tlvs.is_empty() {
            ensure!(tlvs.len() >= 3, "truncated TLV");
            let n = u16::from_be_bytes([tlvs[1], tlvs[2]]) as usize;
            tlvs = tlvs.get(3 + n..).context("truncated TLV value")?;
        }
        Ok(IngressAddr {
            addr: SocketAddr::new(src, port),
            source: ProxyV2,
        })
    } else {
        ensure!(
            mode != "proxy_v2" && buf.starts_with(b"PROXY TCP"),
            "proxy signature"
        );
        let mut n = 12;
        while &buf[n - 2..n] != b"\r\n" {
            ensure!(n < 107, "proxy header too long");
            buf[n] = stream.read_u8().await?;
            n += 1;
        }
        let fields: Vec<_> = std::str::from_utf8(&buf[..n - 2])?.split(' ').collect();
        ensure!(
            fields.len() == 6 && matches!(fields[1], "TCP4" | "TCP6"),
            "proxy fields"
        );
        let mut src = None;
        for i in 2..4 {
            let ip = fields[i].parse::<IpAddr>()?;
            let port = fields[i + 2].parse::<u16>()?;
            ensure!(
                ip.is_ipv4() == (fields[1] == "TCP4") && port > 0,
                "proxy family/port"
            );
            let addr = SocketAddr::new(valid(ip)?, port);
            if i == 2 {
                src = Some(addr);
            }
        }
        Ok(IngressAddr {
            addr: src.unwrap(),
            source: ProxyV1,
        })
    }
}

fn split_quoted(s: &str, sep: char) -> Result<Vec<&str>> {
    let mut result = Vec::new();
    let (mut quote, mut escape, mut start) = (false, false, 0);
    for (i, c) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match c {
            '\\' if quote => escape = true,
            '"' => quote = !quote,
            _ if c == sep && !quote => {
                result.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    ensure!(!quote && !escape, "unclosed quote");
    result.push(s[start..].trim());
    Ok(result)
}
fn forwarded(s: &str) -> Result<SocketAddr> {
    let mut addr = None;
    for pair in split_quoted(s, ';')? {
        let (key, value) = pair.split_once('=').context("invalid forwarded pair")?;
        ensure!(!key.is_empty() && !value.is_empty(), "missing pair");
        if key.eq_ignore_ascii_case("for") {
            ensure!(addr.is_none(), "duplicate for");
            let mut text = String::new();
            if let Some(v) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                let mut chars = v.chars();
                while let Some(c) = chars.next() {
                    ensure!(c != '"', "invalid quote");
                    text.push(if c == '\\' {
                        chars.next().context("escape")?
                    } else {
                        c
                    });
                }
            } else {
                ensure!(!value.contains(':'), "quote address");
                text.push_str(value);
            }
            addr = Some(endpoint(&text)?);
        }
    }
    addr.context("missing for")
}
fn trusted(nets: &[IpNet], ip: IpAddr) -> bool {
    nets.iter().any(|n| n.contains(&ip.to_canonical()))
}
fn http_addr(value: &str, source: IngressSource, nets: &[IpNet]) -> Result<SocketAddr> {
    ensure!(value.len() <= 4096, "too long");
    if source == XRealIp {
        return Ok(SocketAddr::new(valid(value.trim().parse()?)?, 0));
    }
    let parts = split_quoted(value, ',')?;
    ensure!(parts.len() <= 16, "too many hops");
    let chain = parts
        .into_iter()
        .map(|s| {
            if source == Forwarded {
                forwarded(s)
            } else {
                endpoint(s)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(chain
        .iter()
        .rev()
        .find(|a| !trusted(nets, a.ip()))
        .copied()
        .unwrap_or(chain[0]))
}

pub fn configure(
    mut tcp: TcpServerConfig,
    mut ws: WebSocketServerConfig,
) -> Result<(TcpServerConfig, WebSocketServerConfig)> {
    let mode = std::env::var("PRIVCHAT_TCP_PROXY").unwrap_or_else(|_| "direct".into());
    let header = std::env::var("PRIVCHAT_WS_PROXY")
        .unwrap_or_else(|_| "direct".into())
        .to_ascii_lowercase();
    if mode == "direct" && header == "direct" {
        return Ok((tcp, ws));
    }
    let nets = std::env::var("PRIVCHAT_TRUSTED_PROXIES")?
        .split(',')
        .map(|s| s.trim().parse())
        .collect::<Result<Vec<IpNet>, _>>()?;
    ensure!(!nets.is_empty(), "missing proxy CIDR");
    if mode != "direct" {
        ensure!(
            matches!(mode.as_str(), "proxy_v1" | "proxy_v2" | "proxy_v1_or_v2"),
            "invalid TCP proxy mode"
        );
        let allowed = nets.clone();
        tcp = tcp.before_tls(std::sync::Arc::new(move |stream| {
            let mode = mode.clone();
            let allowed = allowed.clone();
            Box::pin(async move {
                if !trusted(&allowed, stream.peer_addr()?.ip()) {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                proxy(stream, &mode).await.map_err(std::io::Error::other)
            })
        }));
    }
    if header != "direct" {
        let source = match header.as_str() {
            "x-forwarded-for" => XForwardedFor,
            "x-real-ip" => XRealIp,
            "forwarded" => Forwarded,
            _ => bail!("invalid WS proxy header"),
        };
        ws = ws.on_upgrade(move |peer, headers| {
            if !trusted(&nets, peer.ip()) {
                return None;
            }
            let mut values = headers.get_all(header.as_str()).iter();
            let value = values.next()?.to_str().ok()?;
            if values.next().is_some() {
                return None;
            }
            Some(IngressAddr {
                addr: http_addr(value, source, &nets).ok()?,
                source,
            })
        });
    }
    Ok((tcp, ws))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn select_trusted_chain() {
        let nets = ["10.0.0.0/24".parse().unwrap()];
        assert_eq!(
            http_addr("192.0.2.1, 203.0.113.10, 10.0.0.11", XForwardedFor, &nets)
                .unwrap()
                .to_string(),
            "203.0.113.10:0"
        );
        assert_eq!(
            http_addr("for=\"[2001:db8::1]:443\";proto=https", Forwarded, &nets)
                .unwrap()
                .to_string(),
            "[2001:db8::1]:443"
        );
        assert!(http_addr("for=unknown", Forwarded, &nets).is_err());
        assert!(http_addr("for=1.1.1.1;for=2.2.2.2", Forwarded, &nets).is_err());
        assert!(!trusted(&nets, "192.0.2.1".parse().unwrap()));
    }
    #[tokio::test]
    async fn proxy_prefix_only() {
        let mut v2 = SIGNATURE.to_vec();
        v2.extend([33, 17, 0, 12, 203, 0, 113, 10, 10, 0, 0, 2, 48, 57, 1, 187]);
        for mut prefix in [
            b"PROXY TCP4 203.0.113.10 10.0.0.2 12345 443\r\n".to_vec(),
            v2,
        ] {
            prefix.extend(b"tls");
            let mut input = prefix.as_slice();
            assert_eq!(
                proxy(&mut input, "proxy_v1_or_v2")
                    .await
                    .unwrap()
                    .addr
                    .to_string(),
                "203.0.113.10:12345"
            );
            assert_eq!(input, b"tls");
        }
    }
}
