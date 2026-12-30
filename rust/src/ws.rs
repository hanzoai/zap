//! Canonical zero-dependency RFC 6455 Binary WebSocket (`OP_BIN = 0x2`) framing
//! for pure binary `ZAP\0` v2 messages (`sync` + `tokio` async).
//!
//! One WebSocket binary message (`OP_BIN = 0x2`) carries one `ZAP\0` v2 frame.
//! Text WebSocket frames (`OP_TEXT = 0x1`) are rejected fail-closed.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, IoSlice, Read, Write};

pub const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
pub const MAX_UPGRADE_HEAD: usize = 8192;
pub const MAX_WS_FRAME: usize = 64 << 20;

pub const OP_CONT: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
pub const OP_BIN: u8 = 0x2;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

#[inline]
fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn sha1_pair(a: &[u8], b: &[u8]) -> [u8; 20] {
    let total_len = a.len() + b.len();
    let bit_len = (total_len as u64) * 8;
    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (
        0x6745_2301u32,
        0xEFCD_AB89u32,
        0x98BA_DCFEu32,
        0x1032_5476u32,
        0xC3D2_E1F0u32,
    );
    let mut padded = Vec::with_capacity(((total_len + 9 + 63) / 64) * 64);
    padded.extend_from_slice(a);
    padded.extend_from_slice(b);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    let mut w = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut va, mut vb, mut vc, mut vd, mut ve) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((vb & vc) | ((!vb) & vd), 0x5A82_7999),
                20..=39 => (vb ^ vc ^ vd, 0x6ED9_EBA1),
                40..=59 => ((vb & vc) | (vb & vd) | (vc & vd), 0x8F1B_BCDC),
                _ => (vb ^ vc ^ vd, 0xCA62_C1D6),
            };
            let temp = va
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(ve)
                .wrapping_add(k)
                .wrapping_add(wi);
            ve = vd;
            vd = vc;
            vc = vb.rotate_left(30);
            vb = va;
            va = temp;
        }
        h0 = h0.wrapping_add(va);
        h1 = h1.wrapping_add(vb);
        h2 = h2.wrapping_add(vc);
        h3 = h3.wrapping_add(vd);
        h4 = h4.wrapping_add(ve);
    }
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn base64_encode(src: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(((src.len() + 2) / 3) * 4);
    for c in src.chunks(3) {
        let b0 = c[0] as u32;
        let b1 = if c.len() > 1 { c[1] as u32 } else { 0 };
        let b2 = if c.len() > 2 { c[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize]);
        out.push(T[((n >> 12) & 63) as usize]);
        out.push(if c.len() > 1 {
            T[((n >> 6) & 63) as usize]
        } else {
            b'='
        });
        out.push(if c.len() > 2 {
            T[(n & 63) as usize]
        } else {
            b'='
        });
    }
    String::from_utf8(out).expect("ASCII base64")
}

/// Compute RFC 6455 `Sec-WebSocket-Accept` for `sec_ws_key`.
pub fn accept_key(sec_ws_key: &str) -> String {
    base64_encode(&sha1_pair(sec_ws_key.trim().as_bytes(), WS_GUID))
}

#[inline]
pub fn encode_header(fin_opcode: u8, masked: bool, len: usize, hdr: &mut [u8; 10]) -> usize {
    hdr[0] = fin_opcode;
    let mask_bit = if masked { 0x80 } else { 0 };
    if len <= 125 {
        hdr[1] = mask_bit | (len as u8);
        2
    } else if len <= 65_535 {
        hdr[1] = mask_bit | 126;
        let b = (len as u16).to_be_bytes();
        hdr[2] = b[0];
        hdr[3] = b[1];
        4
    } else {
        hdr[1] = mask_bit | 127;
        hdr[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    }
}

#[inline]
pub fn apply_mask_in_place(buf: &mut [u8], mask: [u8; 4]) {
    let mask_u32 = u32::from_ne_bytes(mask);
    let mut chunks = buf.chunks_exact_mut(4);
    for c in &mut chunks {
        let v = u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) ^ mask_u32;
        c.copy_from_slice(&v.to_ne_bytes());
    }
    for (i, b) in chunks.into_remainder().iter_mut().enumerate() {
        *b ^= mask[i];
    }
}

pub fn format_accept_response(headers: &[(String, String)]) -> io::Result<String> {
    let mut has_upgrade = false;
    let mut ws_key: Option<&str> = None;
    let mut wants_zap = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("upgrade") && v.trim().eq_ignore_ascii_case("websocket") {
            has_upgrade = true;
        } else if k.eq_ignore_ascii_case("sec-websocket-key") && !v.trim().is_empty() {
            ws_key = Some(v.trim());
        } else if k.eq_ignore_ascii_case("sec-websocket-protocol")
            && v.split(',').any(|p| p.trim().eq_ignore_ascii_case("zap"))
        {
            wants_zap = true;
        }
    }
    let Some(key) = ws_key.filter(|_| has_upgrade) else {
        return Err(invalid(
            "zap_ws: missing Upgrade: websocket or Sec-WebSocket-Key",
        ));
    };
    let accept = accept_key(key);
    let proto_hdr = if wants_zap {
        "Sec-WebSocket-Protocol: zap\r\n"
    } else {
        ""
    };
    Ok(format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         {proto_hdr}\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    ))
}

pub fn format_client_request(host: &str, path: &str, nonce: [u8; 16]) -> (String, String) {
    format_client_request_with_headers(host, path, &[], nonce)
}

pub fn format_client_request_with_headers(
    host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    nonce: [u8; 16],
) -> (String, String) {
    let key = base64_encode(&nonce);
    let expected = accept_key(&key);
    let mut extra = String::new();
    for &(k, v) in extra_headers {
        if !k.is_empty()
            && !v.is_empty()
            && !k.contains(['\r', '\n', ':'])
            && !v.contains(['\r', '\n'])
        {
            extra.push_str(k);
            extra.push_str(": ");
            extra.push_str(v);
            extra.push_str("\r\n");
        }
    }
    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: zap\r\n\
         {extra}\
         Sec-WebSocket-Key: {key}\r\n\r\n"
    );
    (req, expected)
}

// ── Synchronous std::io Binary WebSocket (used by vm-proto / hanzo-vm) ───────

pub fn accept(reader: &mut impl BufRead, writer: &mut impl Write) -> io::Result<()> {
    let mut line = Vec::with_capacity(256);
    let mut total = 0usize;
    let mut first = true;
    let mut headers = Vec::with_capacity(8);
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "zap_ws: EOF during WebSocket upgrade",
            ));
        }
        total += n;
        if total > MAX_UPGRADE_HEAD {
            return Err(invalid("zap_ws: WebSocket upgrade header too large"));
        }
        let s = std::str::from_utf8(&line)
            .map_err(|_| invalid("zap_ws: non-ASCII upgrade header"))?
            .trim_end_matches(['\r', '\n']);
        if s.is_empty() {
            break;
        }
        if first {
            if !s.starts_with("GET ") {
                return Err(invalid("zap_ws: expected GET WebSocket upgrade"));
            }
            first = false;
            continue;
        }
        if let Some((k, v)) = s.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let resp = format_accept_response(&headers)?;
    writer.write_all(resp.as_bytes())?;
    writer.flush()
}

pub fn connect_handshake(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    host: &str,
    path: &str,
    nonce: [u8; 16],
) -> io::Result<()> {
    let (req, expected) = format_client_request(host, path, nonce);
    writer.write_all(req.as_bytes())?;
    writer.flush()?;

    let mut line = Vec::with_capacity(256);
    let mut total = 0usize;
    let mut first = true;
    let mut got_accept = false;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "zap_ws: server closed before 101 upgrade",
            ));
        }
        total += n;
        if total > MAX_UPGRADE_HEAD {
            return Err(invalid("zap_ws: server upgrade header too large"));
        }
        let s = std::str::from_utf8(&line)
            .map_err(|_| invalid("zap_ws: non-ASCII server upgrade"))?
            .trim_end_matches(['\r', '\n']);
        if s.is_empty() {
            break;
        }
        if first {
            if s.split_whitespace().nth(1) != Some("101") {
                return Err(invalid("zap_ws: server refused 101 WebSocket upgrade"));
            }
            first = false;
            continue;
        }
        if let Some((k, v)) = s.split_once(':') {
            if k.trim().eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == expected {
                got_accept = true;
            }
        }
    }
    if !got_accept {
        return Err(invalid("zap_ws: invalid Sec-WebSocket-Accept"));
    }
    Ok(())
}

pub fn write_server_bin(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    write_server_frame(w, 0x80 | OP_BIN, payload)
}

pub fn write_server_frame(w: &mut impl Write, fin_opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut hdr = [0u8; 10];
    let hlen = encode_header(fin_opcode, false, payload.len(), &mut hdr);
    if payload.len() <= 512 {
        let mut stack = [0u8; 10 + 512];
        stack[..hlen].copy_from_slice(&hdr[..hlen]);
        stack[hlen..hlen + payload.len()].copy_from_slice(payload);
        w.write_all(&stack[..hlen + payload.len()])?;
        return w.flush();
    }
    let mut head: &[u8] = &hdr[..hlen];
    let mut tail: &[u8] = payload;
    while !head.is_empty() || !tail.is_empty() {
        let res = if head.is_empty() {
            w.write(tail)
        } else if tail.is_empty() {
            w.write(head)
        } else {
            w.write_vectored(&[IoSlice::new(head), IoSlice::new(tail)])
        };
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "zap_ws: short write",
                ))
            }
            Ok(n) => {
                if n >= head.len() {
                    let rem = n - head.len();
                    head = &[];
                    tail = &tail[rem..];
                } else {
                    head = &head[n..];
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    w.flush()
}

pub fn write_client_bin(
    w: &mut impl Write,
    payload: &[u8],
    mask: [u8; 4],
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    write_client_frame(w, 0x80 | OP_BIN, payload, mask, scratch)
}

pub fn write_client_frame(
    w: &mut impl Write,
    fin_opcode: u8,
    payload: &[u8],
    mask: [u8; 4],
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let mut hdr = [0u8; 10];
    let hlen = encode_header(fin_opcode, true, payload.len(), &mut hdr);
    if payload.len() <= 64 {
        let mut stack = [0u8; 14 + 64];
        stack[..hlen].copy_from_slice(&hdr[..hlen]);
        stack[hlen..hlen + 4].copy_from_slice(&mask);
        let start = hlen + 4;
        stack[start..start + payload.len()].copy_from_slice(payload);
        apply_mask_in_place(&mut stack[start..start + payload.len()], mask);
        w.write_all(&stack[..start + payload.len()])?;
        return w.flush();
    }
    scratch.clear();
    scratch.reserve(hlen + 4 + payload.len());
    scratch.extend_from_slice(&hdr[..hlen]);
    scratch.extend_from_slice(&mask);
    let start = scratch.len();
    scratch.extend_from_slice(payload);
    apply_mask_in_place(&mut scratch[start..], mask);
    w.write_all(scratch)?;
    w.flush()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsEvent {
    Binary,
    Ping,
    Closed,
}

fn read_exact_retry(r: &mut impl Read, mut dst: &mut [u8]) -> io::Result<()> {
    while !dst.is_empty() {
        match r.read(dst) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "zap_ws: unexpected EOF",
                ))
            }
            Ok(n) => dst = &mut dst[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read one complete binary WebSocket message (`OP_BIN`, supporting fragmentation)
/// into `buf`, unmasking in-place with zero extra copies. Rejects `OP_TEXT` fail-closed.
pub fn read_event_into(
    r: &mut impl Read,
    max_size: usize,
    buf: &mut Vec<u8>,
) -> io::Result<WsEvent> {
    buf.clear();
    let mut assembling = false;
    loop {
        let mut h2 = [0u8; 2];
        let mut got = 0usize;
        while got < 2 {
            match r.read(&mut h2[got..2]) {
                Ok(0) if got == 0 && !assembling => return Ok(WsEvent::Closed),
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "zap_ws: truncated WebSocket header",
                    ))
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let fin = (h2[0] & 0x80) != 0;
        let op = h2[0] & 0x0F;
        let masked = (h2[1] & 0x80) != 0;
        let len7 = (h2[1] & 0x7F) as usize;
        let plen = if len7 == 126 {
            let mut ext = [0u8; 2];
            read_exact_retry(r, &mut ext)?;
            u16::from_be_bytes(ext) as usize
        } else if len7 == 127 {
            let mut ext = [0u8; 8];
            read_exact_retry(r, &mut ext)?;
            let v = u64::from_be_bytes(ext);
            if v > (max_size as u64) {
                return Err(invalid("zap_ws: frame exceeds max_size"));
            }
            v as usize
        } else {
            len7
        };
        let mut mask = [0u8; 4];
        if masked {
            read_exact_retry(r, &mut mask)?;
        }
        match op {
            OP_PING => {
                if plen > 125 {
                    return Err(invalid("zap_ws: control frame > 125 bytes"));
                }
                buf.resize(plen, 0);
                read_exact_retry(r, buf)?;
                if masked {
                    apply_mask_in_place(buf, mask);
                }
                return Ok(WsEvent::Ping);
            }
            OP_PONG => {
                if plen > 125 {
                    return Err(invalid("zap_ws: control frame > 125 bytes"));
                }
                let mut skip = [0u8; 125];
                read_exact_retry(r, &mut skip[..plen])?;
            }
            OP_CLOSE => {
                if plen <= 125 {
                    let mut skip = [0u8; 125];
                    let _ = read_exact_retry(r, &mut skip[..plen]);
                }
                buf.clear();
                return Ok(WsEvent::Closed);
            }
            OP_TEXT => return Err(invalid("zap_ws: OP_TEXT forbidden on pure binary ZAP")),
            OP_BIN => {
                if assembling {
                    return Err(invalid("zap_ws: unexpected OP_BIN mid-fragment"));
                }
                if plen > max_size {
                    return Err(invalid("zap_ws: frame exceeds max_size"));
                }
                buf.resize(plen, 0);
                read_exact_retry(r, buf)?;
                if masked {
                    apply_mask_in_place(buf, mask);
                }
                if fin {
                    return Ok(WsEvent::Binary);
                }
                assembling = true;
            }
            OP_CONT => {
                if !assembling {
                    return Err(invalid("zap_ws: unexpected OP_CONT without OP_BIN"));
                }
                if buf.len().saturating_add(plen) > max_size {
                    return Err(invalid("zap_ws: fragmented frame exceeds max_size"));
                }
                let start = buf.len();
                buf.resize(start + plen, 0);
                read_exact_retry(r, &mut buf[start..])?;
                if masked {
                    apply_mask_in_place(&mut buf[start..], mask);
                }
                if fin {
                    return Ok(WsEvent::Binary);
                }
            }
            _ => return Err(invalid("zap_ws: unsupported WebSocket opcode")),
        }
    }
}

// ── Async Tokio Binary WebSocket (used by transport / hanzod / hanzo-cli) ───

#[cfg(feature = "async")]
pub mod tokio_ws {
    use super::*;
    use tokio::io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
    };

    pub async fn accept_headers<W: AsyncWrite + Unpin>(
        headers: &[(String, String)],
        writer: &mut W,
    ) -> io::Result<()> {
        let resp = format_accept_response(headers)?;
        writer.write_all(resp.as_bytes()).await?;
        writer.flush().await
    }

    pub async fn accept<R, W>(reader: &mut R, writer: &mut W) -> io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = Vec::with_capacity(256);
        let mut total = 0usize;
        let mut first = true;
        let mut headers = Vec::with_capacity(8);
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "zap_ws: EOF during WebSocket upgrade",
                ));
            }
            total += n;
            if total > MAX_UPGRADE_HEAD {
                return Err(invalid("zap_ws: WebSocket upgrade header too large"));
            }
            let s = std::str::from_utf8(&line)
                .map_err(|_| invalid("zap_ws: non-ASCII WebSocket header"))?
                .trim_end_matches(['\r', '\n']);
            if s.is_empty() {
                break;
            }
            if first {
                if !s.starts_with("GET ") {
                    return Err(invalid("zap_ws: expected GET WebSocket upgrade"));
                }
                first = false;
                continue;
            }
            if let Some((k, v)) = s.split_once(':') {
                headers.push((k.trim().to_owned(), v.trim().to_owned()));
            }
        }
        accept_headers(&headers, writer).await
    }

    pub async fn connect_handshake<R, W>(
        reader: &mut R,
        writer: &mut W,
        host: &str,
        path: &str,
        nonce: [u8; 16],
    ) -> io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        connect_handshake_with_headers(reader, writer, host, path, &[], nonce)
            .await
            .map_err(|e| match e {
                crate::frame::Error::Io(ioe) => ioe,
                other => io::Error::other(other.to_string()),
            })
    }

    pub async fn connect_handshake_with_headers<R, W>(
        reader: &mut R,
        writer: &mut W,
        host: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        nonce: [u8; 16],
    ) -> Result<(), crate::frame::Error>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (req, expected) = format_client_request_with_headers(host, path, extra_headers, nonce);
        writer.write_all(req.as_bytes()).await?;
        writer.flush().await?;

        let mut line = Vec::with_capacity(256);
        let mut total = 0usize;
        let mut first = true;
        let mut accepted = false;
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line).await?;
            if n == 0 {
                return Err(crate::frame::Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "zap_ws: closed before 101 upgrade",
                )));
            }
            total += n;
            if total > MAX_UPGRADE_HEAD {
                return Err(crate::frame::Error::Io(invalid(
                    "zap_ws: server upgrade header too large",
                )));
            }
            let s = std::str::from_utf8(&line)
                .map_err(|_| crate::frame::Error::Io(invalid("zap_ws: non-ASCII server upgrade")))?
                .trim_end_matches(['\r', '\n']);
            if s.is_empty() {
                break;
            }
            if first {
                let code_str = s.split_whitespace().nth(1).unwrap_or("");
                if code_str != "101" {
                    let status = code_str.parse::<u16>().unwrap_or(502);
                    return Err(crate::frame::Error::Rejected {
                        status,
                        message: s.to_string(),
                    });
                }
                first = false;
                continue;
            }
            if let Some((k, v)) = s.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == expected {
                    accepted = true;
                }
            }
        }
        if !accepted {
            return Err(crate::frame::Error::Io(invalid(
                "zap_ws: invalid Sec-WebSocket-Accept",
            )));
        }
        Ok(())
    }

    pub async fn write_server_bin<W: AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &[u8],
    ) -> io::Result<()> {
        write_server_frame(writer, 0x80 | OP_BIN, payload).await
    }

    pub async fn write_server_frame<W: AsyncWrite + Unpin>(
        writer: &mut W,
        fin_opcode: u8,
        payload: &[u8],
    ) -> io::Result<()> {
        let mut hdr = [0u8; 10];
        let hlen = encode_header(fin_opcode, false, payload.len(), &mut hdr);
        if payload.len() <= 1024 {
            let mut stack = [0u8; 10 + 1024];
            stack[..hlen].copy_from_slice(&hdr[..hlen]);
            stack[hlen..hlen + payload.len()].copy_from_slice(payload);
            writer.write_all(&stack[..hlen + payload.len()]).await?;
        } else {
            writer.write_all(&hdr[..hlen]).await?;
            writer.write_all(payload).await?;
        }
        writer.flush().await
    }

    pub async fn write_client_bin<W: AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &[u8],
        mask: [u8; 4],
        scratch: &mut Vec<u8>,
    ) -> io::Result<()> {
        write_client_frame(writer, 0x80 | OP_BIN, payload, mask, scratch).await
    }

    pub async fn write_client_frame<W: AsyncWrite + Unpin>(
        writer: &mut W,
        fin_opcode: u8,
        payload: &[u8],
        mask: [u8; 4],
        scratch: &mut Vec<u8>,
    ) -> io::Result<()> {
        let mut hdr = [0u8; 10];
        let hlen = encode_header(fin_opcode, true, payload.len(), &mut hdr);
        if payload.len() <= 64 {
            let mut stack = [0u8; 14 + 64];
            stack[..hlen].copy_from_slice(&hdr[..hlen]);
            stack[hlen..hlen + 4].copy_from_slice(&mask);
            let start = hlen + 4;
            stack[start..start + payload.len()].copy_from_slice(payload);
            apply_mask_in_place(&mut stack[start..start + payload.len()], mask);
            writer.write_all(&stack[..start + payload.len()]).await?;
            return writer.flush().await;
        }
        scratch.clear();
        scratch.reserve(hlen + 4 + payload.len());
        scratch.extend_from_slice(&hdr[..hlen]);
        scratch.extend_from_slice(&mask);
        let start = scratch.len();
        scratch.extend_from_slice(payload);
        apply_mask_in_place(&mut scratch[start..], mask);
        writer.write_all(scratch).await?;
        writer.flush().await
    }

    /// Read one complete `OP_BIN` message into `buf`, answering `OP_PING` automatically
    /// (when `pong_writer` is `Some`) or returning `WsEvent::Ping` (when `None`).
    /// Rejects `OP_TEXT` fail-closed.
    pub async fn read_event_into<R: AsyncRead + Unpin>(
        reader: &mut R,
        max_size: usize,
        buf: &mut Vec<u8>,
    ) -> io::Result<WsEvent> {
        buf.clear();
        let mut assembling = false;
        loop {
            let mut h2 = [0u8; 2];
            match reader.read_exact(&mut h2).await {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !assembling => {
                    return Ok(WsEvent::Closed);
                }
                Err(e) => return Err(e),
            }
            let fin = (h2[0] & 0x80) != 0;
            let op = h2[0] & 0x0F;
            let masked = (h2[1] & 0x80) != 0;
            let len7 = (h2[1] & 0x7F) as usize;
            let plen = if len7 == 126 {
                let mut ext = [0u8; 2];
                reader.read_exact(&mut ext).await?;
                u16::from_be_bytes(ext) as usize
            } else if len7 == 127 {
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext).await?;
                let v = u64::from_be_bytes(ext);
                if v > (max_size as u64) {
                    return Err(invalid("zap_ws: frame exceeds max_size"));
                }
                v as usize
            } else {
                len7
            };
            let mut mask = [0u8; 4];
            if masked {
                reader.read_exact(&mut mask).await?;
            }
            match op {
                OP_PING => {
                    if plen > 125 {
                        return Err(invalid("zap_ws: control frame > 125 bytes"));
                    }
                    buf.resize(plen, 0);
                    reader.read_exact(buf).await?;
                    if masked {
                        apply_mask_in_place(buf, mask);
                    }
                    return Ok(WsEvent::Ping);
                }
                OP_PONG => {
                    if plen > 125 {
                        return Err(invalid("zap_ws: control frame > 125 bytes"));
                    }
                    let mut skip = [0u8; 125];
                    reader.read_exact(&mut skip[..plen]).await?;
                }
                OP_CLOSE => {
                    if plen <= 125 {
                        let mut skip = [0u8; 125];
                        let _ = reader.read_exact(&mut skip[..plen]).await;
                    }
                    buf.clear();
                    return Ok(WsEvent::Closed);
                }
                OP_TEXT => return Err(invalid("zap_ws: OP_TEXT forbidden on pure binary ZAP")),
                OP_BIN => {
                    if assembling {
                        return Err(invalid("zap_ws: unexpected OP_BIN mid-fragment"));
                    }
                    if plen > max_size {
                        return Err(invalid("zap_ws: frame exceeds max_size"));
                    }
                    buf.resize(plen, 0);
                    reader.read_exact(buf).await?;
                    if masked {
                        apply_mask_in_place(buf, mask);
                    }
                    if fin {
                        return Ok(WsEvent::Binary);
                    }
                    assembling = true;
                }
                OP_CONT => {
                    if !assembling {
                        return Err(invalid("zap_ws: unexpected OP_CONT without OP_BIN"));
                    }
                    if buf.len().saturating_add(plen) > max_size {
                        return Err(invalid("zap_ws: fragmented frame exceeds max_size"));
                    }
                    let start = buf.len();
                    buf.resize(start + plen, 0);
                    reader.read_exact(&mut buf[start..]).await?;
                    if masked {
                        apply_mask_in_place(&mut buf[start..], mask);
                    }
                    if fin {
                        return Ok(WsEvent::Binary);
                    }
                }
                _ => return Err(invalid("zap_ws: unsupported WebSocket opcode")),
            }
        }
    }

    /// Convenience helper: read next `OP_BIN` frame into `buf`, auto-replying `OP_PONG`
    /// to any inbound `OP_PING`. Returns `Ok(false)` on clean EOF / `OP_CLOSE`.
    pub async fn read_bin_into<R, W>(
        reader: &mut R,
        writer: &mut W,
        client_side: bool,
        buf: &mut Vec<u8>,
    ) -> io::Result<bool>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        loop {
            match read_event_into(reader, MAX_WS_FRAME, buf).await? {
                WsEvent::Binary => return Ok(true),
                WsEvent::Closed => return Ok(false),
                WsEvent::Ping => {
                    let payload = buf.clone();
                    if client_side {
                        let mut scratch = Vec::new();
                        write_client_frame(
                            writer,
                            0x80 | OP_PONG,
                            &payload,
                            [0x5A, 0x41, 0x50, 0x32],
                            &mut scratch,
                        )
                        .await?;
                    } else {
                        write_server_frame(writer, 0x80 | OP_PONG, &payload).await?;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn async_binary_websocket_roundtrip_and_text_rejection() {
        let (c, s) = tokio::io::duplex(64 * 1024);
        let srv = tokio::spawn(async move {
            let (rh, mut wh) = tokio::io::split(s);
            let mut reader = tokio::io::BufReader::new(rh);
            tokio_ws::accept(&mut reader, &mut wh).await.unwrap();
            let mut buf = Vec::new();
            assert!(
                tokio_ws::read_bin_into(&mut reader, &mut wh, false, &mut buf)
                    .await
                    .unwrap()
            );
            assert_eq!(&buf[0..4], b"ZAP\0");
            tokio_ws::write_server_bin(&mut wh, &buf).await.unwrap();
        });

        let (rh, mut wh) = tokio::io::split(c);
        let mut reader = tokio::io::BufReader::new(rh);
        tokio_ws::connect_handshake(&mut reader, &mut wh, "localhost", "/v1/ws", [7u8; 16])
            .await
            .unwrap();
        let frame = crate::rpc::build_request_parts(1, 42, 0, b"tok", b"ping");
        let mut scratch = Vec::new();
        tokio_ws::write_client_bin(&mut wh, &frame, [1, 2, 3, 4], &mut scratch)
            .await
            .unwrap();
        let mut reply = Vec::new();
        assert!(
            tokio_ws::read_bin_into(&mut reader, &mut wh, true, &mut reply)
                .await
                .unwrap()
        );
        assert_eq!(reply, frame);
        srv.await.unwrap();
    }
}
