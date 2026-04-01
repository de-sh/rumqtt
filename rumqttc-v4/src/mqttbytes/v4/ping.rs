use super::Error;
use bytes::BytesMut;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingReq;

impl PingReq {
    #[must_use]
    pub const fn size(&self) -> usize {
        2
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        Ok(mqttbytes_core::ping::write_pingreq(payload))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingResp;

impl PingResp {
    #[must_use]
    pub const fn size(&self) -> usize {
        2
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        Ok(mqttbytes_core::ping::write_pingresp(payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pingreq_write_produces_correct_bytes() {
        let mut buf = BytesMut::new();
        let len = PingReq.write(&mut buf).unwrap();
        assert_eq!(len, 2);
        assert_eq!(buf.as_ref(), &[0xC0, 0x00]);
    }

    #[test]
    fn pingresp_write_produces_correct_bytes() {
        let mut buf = BytesMut::new();
        let len = PingResp.write(&mut buf).unwrap();
        assert_eq!(len, 2);
        assert_eq!(buf.as_ref(), &[0xD0, 0x00]);
    }

    #[test]
    fn pingreq_size() {
        assert_eq!(PingReq.size(), 2);
    }

    #[test]
    fn pingresp_size() {
        assert_eq!(PingResp.size(), 2);
    }
}
