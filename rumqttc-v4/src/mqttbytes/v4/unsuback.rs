use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::mqttbytes::{Error, FixedHeader, read_u16};

/// Acknowledgement to unsubscribe
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubAck {
    pub pkid: u16,
}

impl UnsubAck {
    #[must_use]
    pub const fn new(pkid: u16) -> Self {
        Self { pkid }
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        4
    }

    pub fn read(fixed_header: FixedHeader, mut bytes: Bytes) -> Result<Self, Error> {
        if fixed_header.remaining_len != 2 {
            return Err(Error::PayloadSizeIncorrect);
        }

        let variable_header_index = fixed_header.header_len;
        bytes.advance(variable_header_index);
        let pkid = read_u16(&mut bytes)?;
        let unsuback = Self { pkid };

        Ok(unsuback)
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        payload.put_slice(&[0xB0, 0x02]);
        payload.put_u16(self.pkid);
        Ok(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mqttbytes::parse_fixed_header;
    use bytes::BytesMut;

    #[test]
    fn new_and_size() {
        let ack = UnsubAck::new(42);
        assert_eq!(ack.pkid, 42);
        assert_eq!(ack.size(), 4);
    }

    #[test]
    fn write_produces_correct_bytes() {
        let ack = UnsubAck::new(1);
        let mut buf = BytesMut::new();
        let len = ack.write(&mut buf).unwrap();
        assert_eq!(len, 4);
        assert_eq!(buf.as_ref(), &[0xB0, 0x02, 0x00, 0x01]);
    }

    #[test]
    fn read_round_trip() {
        let ack = UnsubAck::new(5);
        let mut buf = BytesMut::new();
        ack.write(&mut buf).unwrap();
        let fixed_header = parse_fixed_header(buf.iter()).unwrap();
        let bytes = buf.freeze();
        let parsed = UnsubAck::read(fixed_header, bytes).unwrap();
        assert_eq!(parsed.pkid, 5);
    }

    #[test]
    fn read_wrong_remaining_len_returns_error() {
        // remaining_len=3 but UnsubAck requires exactly 2
        let stream = &[0xB0u8, 0x03, 0x00, 0x01, 0x00];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let bytes = stream.split_to(fixed_header.frame_length()).freeze();
        assert!(matches!(
            UnsubAck::read(fixed_header, bytes),
            Err(Error::PayloadSizeIncorrect)
        ));
    }
}
