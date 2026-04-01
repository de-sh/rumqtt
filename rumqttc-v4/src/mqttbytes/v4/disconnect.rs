use super::Error;
use bytes::{BufMut, BytesMut};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disconnect;

impl Disconnect {
    #[must_use]
    pub const fn size(&self) -> usize {
        2
    }

    pub fn write(&self, payload: &mut BytesMut) -> Result<usize, Error> {
        payload.put_slice(&[0xE0, 0x00]);
        Ok(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_two() {
        assert_eq!(Disconnect.size(), 2);
    }

    #[test]
    fn write_produces_correct_bytes() {
        let mut buf = BytesMut::new();
        let len = Disconnect.write(&mut buf).unwrap();
        assert_eq!(len, 2);
        assert_eq!(buf.as_ref(), &[0xE0, 0x00]);
    }
}
