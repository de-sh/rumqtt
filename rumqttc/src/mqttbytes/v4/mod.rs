use super::*;

mod codec;
mod connack;
mod connect;
mod disconnect;
mod ping;
mod puback;
mod pubcomp;
mod publish;
mod pubrec;
mod pubrel;
mod suback;
mod subscribe;
mod unsuback;
mod unsubscribe;

pub use codec::*;
pub use connack::*;
pub use connect::*;
pub use disconnect::*;
pub use ping::*;
pub use puback::*;
pub use pubcomp::*;
pub use publish::*;
pub use pubrec::*;
pub use pubrel::*;
pub use suback::*;
pub use subscribe::*;
pub use unsuback::*;
pub use unsubscribe::*;

/// Encapsulates all MQTT packet types
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Connect(Connect),
    ConnAck(ConnAck),
    Publish(Publish),
    PubAck(PubAck),
    PubRec(PubRec),
    PubRel(PubRel),
    PubComp(PubComp),
    Subscribe(Subscribe),
    SubAck(SubAck),
    Unsubscribe(Unsubscribe),
    UnsubAck(UnsubAck),
    PingReq,
    PingResp,
    Disconnect,
}

impl Packet {
    pub fn size(&self) -> usize {
        match self {
            Self::Publish(publish) => publish.size(),
            Self::Subscribe(subscription) => subscription.size(),
            Self::Unsubscribe(unsubscribe) => unsubscribe.size(),
            Self::ConnAck(ack) => ack.size(),
            Self::PubAck(ack) => ack.size(),
            Self::SubAck(ack) => ack.size(),
            Self::UnsubAck(unsuback) => unsuback.size(),
            Self::PubRec(pubrec) => pubrec.size(),
            Self::PubRel(pubrel) => pubrel.size(),
            Self::PubComp(pubcomp) => pubcomp.size(),
            Self::Connect(connect) => connect.size(),
            Self::PingReq => PingReq.size(),
            Self::PingResp => PingResp.size(),
            Self::Disconnect => Disconnect.size(),
        }
    }

    /// Reads a stream of bytes and extracts next MQTT packet out of it
    pub fn read(stream: &mut BytesMut, max_size: usize) -> Result<Self, Error> {
        let fixed_header = check(stream.iter(), max_size)?;

        // Test with a stream with exactly the size to check border panics
        let packet = stream.split_to(fixed_header.frame_length());
        let packet_type = fixed_header.packet_type()?;

        // [MQTT-2.2.2-1][MQTT-2.2.2-2]: Validate fixed header flag bits.
        // PUBREL, SUBSCRIBE and UNSUBSCRIBE MUST have flags = 0b0010; all other
        // non-PUBLISH packet types MUST have flags = 0b0000.
        let flags = fixed_header.byte1 & 0x0F;
        match packet_type {
            PacketType::PubRel | PacketType::Subscribe | PacketType::Unsubscribe => {
                if flags != 0b0010 {
                    return Err(Error::MalformedPacket);
                }
            }
            PacketType::Publish => {} // PUBLISH flags carry DUP/QoS/RETAIN; validated in Publish::read
            _ => {
                if flags != 0 {
                    return Err(Error::MalformedPacket);
                }
            }
        }

        if fixed_header.remaining_len == 0 {
            // no payload packets
            return match packet_type {
                PacketType::PingReq => Ok(Packet::PingReq),
                PacketType::PingResp => Ok(Packet::PingResp),
                PacketType::Disconnect => Ok(Packet::Disconnect),
                _ => Err(Error::PayloadRequired),
            };
        }

        let packet = packet.freeze();
        let packet = match packet_type {
            PacketType::Connect => Packet::Connect(Connect::read(fixed_header, packet)?),
            PacketType::ConnAck => Packet::ConnAck(ConnAck::read(fixed_header, packet)?),
            PacketType::Publish => Packet::Publish(Publish::read(fixed_header, packet)?),
            PacketType::PubAck => Packet::PubAck(PubAck::read(fixed_header, packet)?),
            PacketType::PubRec => Packet::PubRec(PubRec::read(fixed_header, packet)?),
            PacketType::PubRel => Packet::PubRel(PubRel::read(fixed_header, packet)?),
            PacketType::PubComp => Packet::PubComp(PubComp::read(fixed_header, packet)?),
            PacketType::Subscribe => Packet::Subscribe(Subscribe::read(fixed_header, packet)?),
            PacketType::SubAck => Packet::SubAck(SubAck::read(fixed_header, packet)?),
            PacketType::Unsubscribe => {
                Packet::Unsubscribe(Unsubscribe::read(fixed_header, packet)?)
            }
            PacketType::UnsubAck => Packet::UnsubAck(UnsubAck::read(fixed_header, packet)?),
            PacketType::PingReq => Packet::PingReq,
            PacketType::PingResp => Packet::PingResp,
            PacketType::Disconnect => Packet::Disconnect,
        };

        Ok(packet)
    }

    /// Serializes the MQTT packet into a stream of bytes
    pub fn write(&self, stream: &mut BytesMut, max_size: usize) -> Result<usize, Error> {
        if self.size() > max_size {
            return Err(Error::OutgoingPacketTooLarge {
                pkt_size: self.size(),
                max: max_size,
            });
        }

        match self {
            Packet::Connect(c) => c.write(stream),
            Packet::ConnAck(c) => c.write(stream),
            Packet::Publish(p) => p.write(stream),
            Packet::PubAck(p) => p.write(stream),
            Packet::PubRec(p) => p.write(stream),
            Packet::PubRel(p) => p.write(stream),
            Packet::PubComp(p) => p.write(stream),
            Packet::Subscribe(s) => s.write(stream),
            Packet::SubAck(s) => s.write(stream),
            Packet::Unsubscribe(u) => u.write(stream),
            Packet::UnsubAck(u) => u.write(stream),
            Packet::PingReq => PingReq.write(stream),
            Packet::PingResp => PingResp.write(stream),
            Packet::Disconnect => Disconnect.write(stream),
        }
    }
}

/// Return number of remaining length bytes required for encoding length
fn len_len(len: usize) -> usize {
    if len >= 2_097_152 {
        4
    } else if len >= 16_384 {
        3
    } else if len >= 128 {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn pubrel_with_wrong_flags_rejected() {
        // PUBREL byte1 = 0x60 (flags = 0000) instead of required 0x62 (flags = 0010)
        let stream = &[0x60u8, 0x02, 0x00, 0x01];
        let mut buf = BytesMut::from(&stream[..]);
        assert!(matches!(
            Packet::read(&mut buf, 100),
            Err(Error::MalformedPacket)
        ));
    }

    #[test]
    fn subscribe_with_wrong_flags_rejected() {
        // SUBSCRIBE byte1 = 0x80 (flags = 0000) instead of required 0x82 (flags = 0010)
        // payload: pkid(2) + filter_len(2) + 'a'(1) + requested_qos(1) = 6
        let stream = &[0x80u8, 6, 0x00, 0x01, 0x00, 0x01, b'a', 0x00];
        let mut buf = BytesMut::from(&stream[..]);
        assert!(matches!(
            Packet::read(&mut buf, 100),
            Err(Error::MalformedPacket)
        ));
    }

    #[test]
    fn unsubscribe_with_wrong_flags_rejected() {
        // UNSUBSCRIBE byte1 = 0xA0 (flags = 0000) instead of required 0xA2 (flags = 0010)
        // payload: pkid(2) + filter_len(2) + 'a'(1) = 5
        let stream = &[0xA0u8, 5, 0x00, 0x01, 0x00, 0x01, b'a'];
        let mut buf = BytesMut::from(&stream[..]);
        assert!(matches!(
            Packet::read(&mut buf, 100),
            Err(Error::MalformedPacket)
        ));
    }

    #[test]
    fn connack_with_wrong_flags_rejected() {
        // CONNACK byte1 = 0x21 (flags = 0001) instead of required 0x20 (flags = 0000)
        let stream = &[0x21u8, 0x02, 0x00, 0x00];
        let mut buf = BytesMut::from(&stream[..]);
        assert!(matches!(
            Packet::read(&mut buf, 100),
            Err(Error::MalformedPacket)
        ));
    }
}
