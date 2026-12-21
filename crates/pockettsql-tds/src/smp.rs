use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const SMP_SMID: u8 = 0x53;
pub const SMP_SYN: u8 = 0x01;
pub const SMP_ACK: u8 = 0x02;
pub const SMP_FIN: u8 = 0x04;
pub const SMP_DATA: u8 = 0x08;

/// 16-byte MS-SMP (Session Multiplex Protocol) frame header (little-endian fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmpHeader {
    pub flags: u8,
    pub sid: u16,
    pub length: u32,
    pub seqnum: u32,
    pub wndw: u32,
}

impl SmpHeader {
    pub const SIZE: usize = 16;

    pub fn from_bytes(buf: &[u8; 16]) -> io::Result<Self> {
        if buf[0] != SMP_SMID {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid SMP SMID: 0x{:02X}", buf[0]),
            ));
        }
        let length = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if (length as usize) < Self::SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid SMP length: {length}"),
            ));
        }
        Ok(Self {
            flags: buf[1],
            sid: u16::from_le_bytes([buf[2], buf[3]]),
            length,
            seqnum: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            wndw: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }

    pub fn to_bytes(self) -> [u8; 16] {
        let sid = self.sid.to_le_bytes();
        let len = self.length.to_le_bytes();
        let seq = self.seqnum.to_le_bytes();
        let win = self.wndw.to_le_bytes();
        [
            SMP_SMID,
            self.flags,
            sid[0],
            sid[1],
            len[0],
            len[1],
            len[2],
            len[3],
            seq[0],
            seq[1],
            seq[2],
            seq[3],
            win[0],
            win[1],
            win[2],
            win[3],
        ]
    }
}

pub async fn read_smp_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<(SmpHeader, Vec<u8>)>> {
    read_smp_frame_limited(reader, 64 * 1024 * 1024).await
}

pub(crate) async fn read_smp_frame_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_body: usize,
) -> io::Result<Option<(SmpHeader, Vec<u8>)>> {
    let mut hdr_buf = [0u8; SmpHeader::SIZE];
    match reader.read_exact(&mut hdr_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let hdr = SmpHeader::from_bytes(&hdr_buf)?;
    let body_len = (hdr.length as usize).saturating_sub(SmpHeader::SIZE);
    if body_len > max_body {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "SMP frame exceeds message limit"));
    }
    let mut payload = vec![0u8; body_len];
    if body_len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Some((hdr, payload)))
}

pub async fn write_smp_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut hdr: SmpHeader,
    payload: &[u8],
) -> io::Result<()> {
    hdr.length = (SmpHeader::SIZE + payload.len()) as u32;
    writer.write_all(&hdr.to_bytes()).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelogin::{build_prelogin_response, parse_prelogin};

    #[test]
    fn smp_header_roundtrip() {
        let hdr = SmpHeader {
            flags: SMP_DATA,
            sid: 7,
            length: 48,
            seqnum: 3,
            wndw: 8,
        };
        let bytes = hdr.to_bytes();
        assert_eq!(bytes[0], 0x53);
        assert_eq!(bytes[1], SMP_DATA);
        assert_eq!(u16::from_le_bytes([bytes[2], bytes[3]]), 7);
        assert_eq!(
            u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            48
        );
        let parsed = SmpHeader::from_bytes(&bytes).unwrap();
        assert_eq!(parsed, hdr);
    }

    #[test]
    fn parse_prelogin_mars() {
        let resp_on = build_prelogin_response(0x00, true);
        let parsed_on = parse_prelogin(&resp_on);
        assert_eq!(parsed_on.encryption, 0x00);
        assert!(parsed_on.mars);

        let resp_off = build_prelogin_response(0x02, false);
        let parsed_off = parse_prelogin(&resp_off);
        assert_eq!(parsed_off.encryption, 0x02);
        assert!(!parsed_off.mars);
    }
}
