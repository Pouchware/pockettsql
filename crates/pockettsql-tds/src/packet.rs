use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    SqlBatch = 0x01,
    PreTds7Login = 0x02,
    Rpc = 0x03,
    TabularResult = 0x04,
    Attention = 0x06,
    BulkLoad = 0x07,
    FedAuthToken = 0x08,
    TransactionManager = 0x0E,
    Login7 = 0x10,
    Sspi = 0x11,
    PreLogin = 0x12,
}

impl PacketType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::SqlBatch),
            0x02 => Some(Self::PreTds7Login),
            0x03 => Some(Self::Rpc),
            0x04 => Some(Self::TabularResult),
            0x06 => Some(Self::Attention),
            0x07 => Some(Self::BulkLoad),
            0x08 => Some(Self::FedAuthToken),
            0x0E => Some(Self::TransactionManager),
            0x10 => Some(Self::Login7),
            0x11 => Some(Self::Sspi),
            0x12 => Some(Self::PreLogin),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub packet_type: PacketType,
    pub status: u8,
    pub length: u16,
    pub spid: u16,
    pub packet_id: u8,
    pub window: u8,
}

pub const DEFAULT_MAX_TDS_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

impl PacketHeader {
    pub const SIZE: usize = 8;

    // MS-TDS 2.2.3.1.2. Reset flags belong to the first packet. IGNORE
    // belongs to the terminal packet and cancels the entire assembled event.
    pub(crate) fn completed_status(self, initial: u8) -> u8 {
        initial | (self.status & 0x03)
    }

    pub fn from_bytes(buf: &[u8; 8]) -> std::io::Result<Self> {
        let packet_type = PacketType::from_u8(buf[0]).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Unknown TDS packet type: 0x{:02X}", buf[0]),
            )
        })?;
        let length = u16::from_be_bytes([buf[2], buf[3]]);
        if (length as usize) < Self::SIZE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Invalid TDS packet length < {}: {length}", Self::SIZE),
            ));
        }
        if buf[1] & 0x03 == 0x02 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData, "TDS IGNORE requires EOM",
            ));
        }
        Ok(Self {
            packet_type,
            status: buf[1],
            length,
            spid: u16::from_be_bytes([buf[4], buf[5]]),
            packet_id: buf[6],
            window: buf[7],
        })
    }

    pub fn to_bytes(self) -> [u8; 8] {
        let len = self.length.to_be_bytes();
        let spid = self.spid.to_be_bytes();
        [
            self.packet_type as u8,
            self.status,
            len[0],
            len[1],
            spid[0],
            spid[1],
            self.packet_id,
            self.window,
        ]
    }
}

pub async fn read_tds_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(PacketType, u8, Vec<u8>)>> {
    read_tds_message_limited(reader, DEFAULT_MAX_TDS_MESSAGE_BYTES).await
}

pub async fn read_tds_message_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<(PacketType, u8, Vec<u8>)>> {
    let mut payload = Vec::new();
    let mut msg_type = None;
    let mut msg_status = 0u8;

    loop {
        let mut hdr_buf = [0u8; PacketHeader::SIZE];
        match reader.read_exact(&mut hdr_buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && payload.is_empty() => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }

        let hdr = PacketHeader::from_bytes(&hdr_buf)?;
        if msg_type.is_none() {
            msg_type = Some(hdr.packet_type);
            msg_status = hdr.status;
        }

        let body_len = (hdr.length as usize) - PacketHeader::SIZE;
        let new_len = payload.len().saturating_add(body_len);
        if new_len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("TDS message exceeds maximum allowed size ({max_bytes} bytes)"),
            ));
        }
        let start = payload.len();
        payload.resize(new_len, 0);
        if body_len > 0 {
            reader.read_exact(&mut payload[start..]).await?;
        }

        if (hdr.status & 0x01) != 0 {
            msg_status = hdr.completed_status(msg_status);
            break;
        }
    }

    Ok(msg_type.map(|t| (t, msg_status, payload)))
}

/// Cancellation-safe TDS message reader operating on a persistent `BytesMut` buffer.
/// Does not consume bytes from `buf` until a complete message (EOM status bit `0x01`) arrives,
/// making it safe to cancel inside `tokio::select!`.
pub async fn read_tds_message_from_buf<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
    max_bytes: usize,
) -> std::io::Result<Option<(PacketType, u8, Vec<u8>)>> {
    let mut payload = Vec::new();
    match read_tds_message_into(reader, buf, max_bytes, &mut payload).await? {
        Some((t, st)) => Ok(Some((t, st, payload))),
        None => Ok(None),
    }
}

/// Zero-allocation cancellation-safe TDS message reader operating on reusable `buf` and `payload_out`.
pub enum TdsMsgSpan {
    /// Single-packet message residing in `read_buf[PacketHeader::SIZE..pkt_len]`.
    /// Caller must call `read_buf.advance(pkt_len)` after consuming the slice.
    Inline {
        pkt_type: PacketType,
        status: u8,
        pkt_len: usize,
    },
    /// Multi-packet message already assembled into `payload_out` (`read_buf` already advanced).
    Assembled {
        pkt_type: PacketType,
        status: u8,
    },
}

/// Zero-copy fast variant of `read_tds_message_into`: for single-packet messages (the 99.9%
/// OLTP case), avoids copying the payload into `payload_out` and lets the caller borrow
/// `&buf[PacketHeader::SIZE..pkt_len]` directly.
pub async fn read_tds_message_span<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
    max_bytes: usize,
    payload_out: &mut Vec<u8>,
) -> std::io::Result<Option<TdsMsgSpan>> {
    loop {
        if buf.len() >= PacketHeader::SIZE {
            let hdr_arr: [u8; 8] = buf[..PacketHeader::SIZE]
                .try_into()
                .expect("slice len checked");
            let hdr = PacketHeader::from_bytes(&hdr_arr)?;
            let pkt_len = hdr.length as usize;
            let body_len = pkt_len - PacketHeader::SIZE;
            if body_len > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("TDS message exceeds maximum allowed size ({max_bytes} bytes)"),
                ));
            }
            if (hdr.status & 0x01) != 0 && buf.len() >= pkt_len {
                return Ok(Some(TdsMsgSpan::Inline {
                    pkt_type: hdr.packet_type,
                    status: hdr.status,
                    pkt_len,
                }));
            }
            if (hdr.status & 0x01) == 0 {
                // Multi-packet message — delegate to full assembler.
                return Ok(read_tds_message_into(reader, buf, max_bytes, payload_out)
                    .await?
                    .map(|(pkt_type, status)| TdsMsgSpan::Assembled { pkt_type, status }));
            }
        }

        let n = reader.read_buf(buf).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Unexpected EOF reading incomplete TDS packet",
            ));
        }
    }
}

pub async fn read_tds_message_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
    max_bytes: usize,
    payload_out: &mut Vec<u8>,
) -> std::io::Result<Option<(PacketType, u8)>> {
    payload_out.clear();
    loop {
        let mut cursor = 0usize;
        let mut msg_type = None;
        let mut msg_status = 0u8;
        let mut total_payload_len = 0usize;
        let mut packet_count = 0usize;
        let mut complete = false;

        while buf.len() >= cursor + PacketHeader::SIZE {
            let hdr_arr: [u8; 8] = buf[cursor..cursor + PacketHeader::SIZE]
                .try_into()
                .expect("slice len checked");
            let hdr = PacketHeader::from_bytes(&hdr_arr)?;
            if msg_type.is_none() {
                msg_type = Some(hdr.packet_type);
                msg_status = hdr.status;
            }
            let pkt_len = hdr.length as usize;
            let body_len = pkt_len - PacketHeader::SIZE;
            let next_total = total_payload_len.saturating_add(body_len);
            if next_total > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("TDS message exceeds maximum allowed size ({max_bytes} bytes)"),
                ));
            }
            if buf.len() < cursor + pkt_len {
                break;
            }
            total_payload_len = next_total;
            packet_count += 1;
            cursor += pkt_len;
            if (hdr.status & 0x01) != 0 {
                msg_status = hdr.completed_status(msg_status);
                complete = true;
                break;
            }
        }

        if complete {
            payload_out.reserve(total_payload_len);
            let mut off = 0usize;
            for _ in 0..packet_count {
                let pkt_len = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
                payload_out.extend_from_slice(&buf[off + PacketHeader::SIZE..off + pkt_len]);
                off += pkt_len;
            }
            buf.advance(off);
            return Ok(msg_type.map(|t| (t, msg_status)));
        }

        let n = reader.read_buf(buf).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Unexpected EOF reading incomplete TDS packet",
            ));
        }
    }
}

enum BufSlot<'a> {
    Owned(Vec<u8>),
    Borrowed(&'a mut Vec<u8>),
}

impl BufSlot<'_> {
    #[inline]
    fn get_mut(&mut self) -> &mut Vec<u8> {
        match self {
            BufSlot::Owned(v) => v,
            BufSlot::Borrowed(v) => v,
        }
    }
}

pub struct TdsStreamWriter<'a, W: AsyncWrite + Unpin> {
    writer: &'a mut W,
    packet_type: PacketType,
    spid: u16,
    max_body: usize,
    staging: BufSlot<'a>,
    packet_buf: BufSlot<'a>,
    packet_idx: u8,
}

impl<'a, W: AsyncWrite + Unpin> TdsStreamWriter<'a, W> {
    pub fn new(
        writer: &'a mut W,
        packet_type: PacketType,
        spid: u16,
        max_packet_size: usize,
    ) -> Self {
        let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
        Self {
            writer,
            packet_type,
            spid,
            max_body,
            staging: BufSlot::Owned(Vec::with_capacity(max_body * 2)),
            packet_buf: BufSlot::Owned(Vec::with_capacity(PacketHeader::SIZE + max_body)),
            packet_idx: 1,
        }
    }

    pub fn with_buffers(
        writer: &'a mut W,
        packet_type: PacketType,
        spid: u16,
        max_packet_size: usize,
        staging: &'a mut Vec<u8>,
        packet_buf: &'a mut Vec<u8>,
    ) -> Self {
        staging.clear();
        let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
        Self {
            writer,
            packet_type,
            spid,
            max_body,
            staging: BufSlot::Borrowed(staging),
            packet_buf: BufSlot::Borrowed(packet_buf),
            packet_idx: 1,
        }
    }

    pub fn buffer_mut(&mut self) -> &mut Vec<u8> {
        self.staging.get_mut()
    }

    /// Flushes complete packets whenever strictly more than `max_body` bytes are buffered,
    /// keeping at least one final non-empty packet for `finish()`.
    pub async fn flush_full_packets(&mut self) -> std::io::Result<()> {
        while self.staging.get_mut().len() > self.max_body {
            let chunk_len = self.max_body;
            let hdr = PacketHeader {
                packet_type: self.packet_type,
                status: 0x00,
                length: (PacketHeader::SIZE + chunk_len) as u16,
                spid: self.spid,
                packet_id: self.packet_idx,
                window: 0,
            };
            self.packet_idx = self.packet_idx.wrapping_add(1).max(1);
            let pbuf = self.packet_buf.get_mut();
            let sbuf = self.staging.get_mut();
            pbuf.clear();
            pbuf.extend_from_slice(&hdr.to_bytes());
            pbuf.extend_from_slice(&sbuf[..chunk_len]);
            self.writer.write_all(pbuf).await?;
            sbuf.drain(..chunk_len);
        }
        Ok(())
    }

    pub async fn finish(mut self) -> std::io::Result<()> {
        self.flush_full_packets().await?;
        let sbuf = self.staging.get_mut();
        let pbuf = self.packet_buf.get_mut();
        let hdr = PacketHeader {
            packet_type: self.packet_type,
            status: 0x01,
            length: (PacketHeader::SIZE + sbuf.len()) as u16,
            spid: self.spid,
            packet_id: self.packet_idx,
            window: 0,
        };
        pbuf.clear();
        pbuf.extend_from_slice(&hdr.to_bytes());
        pbuf.extend_from_slice(sbuf);
        self.writer.write_all(pbuf).await?;
        sbuf.clear();
        self.writer.flush().await
    }
}

pub async fn write_tds_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    packet_type: PacketType,
    spid: u16,
    max_packet_size: usize,
    payload: &[u8],
) -> std::io::Result<()> {
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    if payload.is_empty() {
        let hdr = PacketHeader {
            packet_type,
            status: 0x01,
            length: PacketHeader::SIZE as u16,
            spid,
            packet_id: 1,
            window: 0,
        };
        writer.write_all(&hdr.to_bytes()).await?;
        writer.flush().await?;
        return Ok(());
    }

    // Stream packet-by-packet using one reusable packet buffer instead of doubling payload RAM.
    let mut pkt_buf = Vec::with_capacity(PacketHeader::SIZE + max_body);
    let mut offset = 0usize;
    let mut pkt_idx = 0usize;
    while offset < payload.len() {
        let end = (offset + max_body).min(payload.len());
        let is_last = end == payload.len();
        let chunk = &payload[offset..end];
        let hdr = PacketHeader {
            packet_type,
            status: if is_last { 0x01 } else { 0x00 },
            length: (PacketHeader::SIZE + chunk.len()) as u16,
            spid,
            packet_id: ((pkt_idx % 255) + 1) as u8,
            window: 0,
        };
        pkt_buf.clear();
        pkt_buf.extend_from_slice(&hdr.to_bytes());
        pkt_buf.extend_from_slice(chunk);
        writer.write_all(&pkt_buf).await?;
        offset = end;
        pkt_idx += 1;
    }
    writer.flush().await
}

/// Zero-allocation fast-path TDS writer reusing `pkt_buf`.
pub async fn write_tds_message_buf<W: AsyncWrite + Unpin>(
    writer: &mut W,
    packet_type: PacketType,
    spid: u16,
    max_packet_size: usize,
    payload: &[u8],
    pkt_buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    if payload.is_empty() {
        let hdr = PacketHeader {
            packet_type,
            status: 0x01,
            length: PacketHeader::SIZE as u16,
            spid,
            packet_id: 1,
            window: 0,
        };
        writer.write_all(&hdr.to_bytes()).await?;
        writer.flush().await?;
        return Ok(());
    }

    if payload.len() <= max_body {
        let hdr = PacketHeader {
            packet_type,
            status: 0x01,
            length: (PacketHeader::SIZE + payload.len()) as u16,
            spid,
            packet_id: 1,
            window: 0,
        };
        let hdr_bytes = hdr.to_bytes();
        let total_len = PacketHeader::SIZE + payload.len();
        if writer.is_write_vectored() {
            let bufs = [
                std::io::IoSlice::new(&hdr_bytes),
                std::io::IoSlice::new(payload),
            ];
            let written = writer.write_vectored(&bufs).await?;
            if written == total_len {
                writer.flush().await?;
                return Ok(());
            }
            if written == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write_vectored returned 0 bytes",
                ));
            }
            if written < PacketHeader::SIZE {
                writer.write_all(&hdr_bytes[written..]).await?;
                writer.write_all(payload).await?;
            } else {
                writer.write_all(&payload[written - PacketHeader::SIZE..]).await?;
            }
            writer.flush().await?;
            return Ok(());
        }
        pkt_buf.clear();
        pkt_buf.reserve(total_len);
        pkt_buf.extend_from_slice(&hdr_bytes);
        pkt_buf.extend_from_slice(payload);
        writer.write_all(pkt_buf).await?;
        writer.flush().await?;
        return Ok(());
    }

    // Multi-packet write: batch up to 16 packets (~64 KiB) per write_all syscall.
    const MAX_BATCH_BYTES: usize = 64 * 1024;
    let mut offset = 0usize;
    let mut pkt_idx = 0usize;
    while offset < payload.len() {
        pkt_buf.clear();
        while offset < payload.len() && pkt_buf.len() + max_packet_size <= MAX_BATCH_BYTES {
            let end = (offset + max_body).min(payload.len());
            let is_last = end == payload.len();
            let chunk = &payload[offset..end];
            let hdr = PacketHeader {
                packet_type,
                status: if is_last { 0x01 } else { 0x00 },
                length: (PacketHeader::SIZE + chunk.len()) as u16,
                spid,
                packet_id: ((pkt_idx % 255) + 1) as u8,
                window: 0,
            };
            pkt_buf.extend_from_slice(&hdr.to_bytes());
            pkt_buf.extend_from_slice(chunk);
            offset = end;
            pkt_idx += 1;
            if pkt_buf.is_empty() {
                break;
            }
        }
        if pkt_buf.is_empty() && offset < payload.len() {
            let end = (offset + max_body).min(payload.len());
            let is_last = end == payload.len();
            let chunk = &payload[offset..end];
            let hdr = PacketHeader {
                packet_type,
                status: if is_last { 0x01 } else { 0x00 },
                length: (PacketHeader::SIZE + chunk.len()) as u16,
                spid,
                packet_id: ((pkt_idx % 255) + 1) as u8,
                window: 0,
            };
            pkt_buf.extend_from_slice(&hdr.to_bytes());
            pkt_buf.extend_from_slice(chunk);
            offset = end;
            pkt_idx += 1;
        }
        writer.write_all(pkt_buf).await?;
    }
    writer.flush().await
}

/// Skip `ALL_HEADERS` (4-byte LE total length including itself) at the start of SQL_BATCH / RPC / TM.
pub fn skip_all_headers(payload: &[u8]) -> &[u8] {
    if payload.len() >= 4 {
        let total_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        if total_len >= 4 && total_len <= payload.len() {
            return &payload[total_len..];
        }
    }
    payload
}

/// MS-TDS ALL_HEADERS transaction descriptor. OutstandingRequestCount
/// includes the current request even when all earlier rows fit one frame.
pub(crate) fn transaction_header(payload: &[u8]) -> Option<([u8; 8], u32)> {
    let total = payload.len() - skip_all_headers(payload).len();
    let mut headers = payload.get(4..total)?;
    let mut transaction = None;
    while !headers.is_empty() {
        let length = u32::from_le_bytes(headers.get(..4)?.try_into().ok()?) as usize;
        if length < 6 {
            return None;
        }
        let (header, rest) = headers.split_at_checked(length)?;
        if header[4..6] == [2, 0] {
            if length != 18 || transaction.is_some() {
                return None;
            }
            transaction = Some((
                header[6..14].try_into().ok()?,
                u32::from_le_bytes(header[14..18].try_into().ok()?),
            ));
        }
        headers = rest;
    }
    transaction
}

#[cfg(test)]
mod transaction_header_tests {
    use super::transaction_header;

    #[test]
    fn transaction_descriptor_requires_a_complete_unambiguous_header_list() {
        let mut frame = vec![28, 0, 0, 0, 6, 0, 0, 0, 3, 0, 18, 0, 0, 0, 2, 0];
        frame.extend([7; 8]);
        frame.extend(258_u32.to_le_bytes());
        for n in 0..frame.len() {
            assert_eq!(transaction_header(&frame[..n]), None);
        }
        assert_eq!(transaction_header(&frame), Some(([7; 8], 258)));
        frame.extend_from_within(10..);
        frame[0] = 46;
        assert_eq!(transaction_header(&frame), None);
        frame[0] = 29;
        assert_eq!(transaction_header(&frame), None);
        frame[0] = 28;
        frame[10] = 0;
        assert_eq!(transaction_header(&frame), None);
    }
}
