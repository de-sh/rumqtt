use super::{
    BufMut, BytesMut, Error, FixedHeader, len_len, read_mqtt_string, read_u16, write_mqtt_string,
    write_remaining_length,
};
use bytes::{Buf, Bytes};

/// Unsubscribe packet
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsubscribe {
    pub pkid: u16,
    pub topics: Vec<String>,
}

impl Unsubscribe {
    pub fn new<S: Into<String>>(topic: S) -> Self {
        Self {
            pkid: 0,
            topics: vec![topic.into()],
        }
    }

    fn len(&self) -> usize {
        // len of pkid + vec![subscribe topics len]
        2 + self.topics.iter().fold(0, |s, t| s + t.len() + 2)
    }

    #[must_use]
    pub fn size(&self) -> usize {
        let len = self.len();
        let remaining_len_size = len_len(len);

        1 + remaining_len_size + len
    }

    pub fn read(fixed_header: FixedHeader, mut bytes: Bytes) -> Result<Self, Error> {
        let variable_header_index = fixed_header.header_len;
        bytes.advance(variable_header_index);

        let pkid = read_u16(&mut bytes)?;

        // Per MQTT 3.1.1 §3.10.3, the payload MUST contain at least one topic filter.
        // remaining_len includes the 2-byte pkid; anything less means no payload at all.
        if fixed_header.remaining_len < 2 {
            return Err(Error::MalformedPacket);
        }

        let mut topics = Vec::with_capacity(1);
        while bytes.has_remaining() {
            topics.push(read_mqtt_string(&mut bytes)?);
        }

        if topics.is_empty() {
            return Err(Error::EmptySubscription);
        }

        Ok(Self { pkid, topics })
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        let remaining_len = self.len();

        payload.put_u8(0xA2);
        let remaining_len_bytes = write_remaining_length(payload, remaining_len)?;
        payload.put_u16(self.pkid);

        for topic in &self.topics {
            write_mqtt_string(payload, topic.as_str());
        }
        Ok(1 + remaining_len_bytes + remaining_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mqttbytes::parse_fixed_header;
    use bytes::BytesMut;

    #[test]
    fn unsubscribe_remaining_len_underflow_rejected() {
        // remaining_len=1: only 1 byte after fixed header, not enough for the 2-byte pkid
        let stream = &[0xA2u8, 0x01, 0x00];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let result = Unsubscribe::read(fixed_header, bytes);
        assert!(
            matches!(
                result,
                Err(Error::MalformedPacket) | Err(Error::InsufficientBytes(_))
            ),
            "expected error for remaining_len < 2, got: {result:?}"
        );
    }

    #[test]
    fn unsubscribe_no_filters_rejected() {
        // remaining_len=2: pkid only, no topic filters — MQTT 3.1.1 §3.10.3 requires at least one
        let stream = &[0xA2u8, 0x02, 0x00, 0x01];
        let mut stream = BytesMut::from(&stream[..]);
        let fixed_header = parse_fixed_header(stream.iter()).unwrap();
        let bytes = stream.split_to(fixed_header.frame_length()).freeze();
        let result = Unsubscribe::read(fixed_header, bytes);
        assert!(
            matches!(result, Err(Error::EmptySubscription)),
            "expected EmptySubscription for no topic filters, got: {result:?}"
        );
    }
}
