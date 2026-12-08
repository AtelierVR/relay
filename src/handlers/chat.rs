/// Chat handler — text messages on a channel, with edition and removal.
///
/// The channel is an opaque `u64` the client computes from a channel name (a CRC-64), `0` being the
/// general channel used when no channel is named. The relay never hashes anything itself: it only
/// routes the value, exactly like the channel id of the `Stream` packets. The channel is part of the
/// rate bucket key, so each channel has its own budget.
///
/// The three operations share the `Chat` packet and are told apart by a sub-type, like the `Stream`
/// sub-types. The relay is the authority of the message: it stamps its identifier and its dates, and
/// resolves the sender from the QUIC connection (never read from the payload). The broadcast carries
/// the whole message and reaches every player of the instance, its author included: the message the
/// author sees is the one the relay stored.
///
/// Request:
///   Post   [iid][0x00][channel: u64][text: string]
///   Edit   [iid][0x01][channel: u64][message: u64][text: string]
///   Remove [iid][0x02][channel: u64][message: u64]
///
/// Broadcast:
///   Post   [iid][0x00][channel: u64][message: u64][sender: u32][created: i64][updated: i64][text]
///   Edit   [iid][0x01][channel: u64][message: u64][sender: u32][created: i64][updated: i64][text]
///   Remove [iid][0x02][channel: u64][message: u64]
///
/// An edit is accepted only from the author of the message; a removal from its author or from a
/// privileged player of the instance (master, moderator, owner).
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::debug;

use crate::{
    handlers::packet::Packet,
    instance::chat::ChatMessage,
    instance::instance::Instance,
    proto::{
        buffer::{PacketReader, PacketWriter},
        header::encode_stream_packet,
        packet_type::PacketType,
    },
};

/// Longest text a client may post, in UTF-8 bytes.
pub const MAX_TEXT_BYTES: usize = 1024;

/// Sub-type of the `Chat` packet.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatSubType {
    Post = 0x00,
    Edit = 0x01,
    Remove = 0x02,
}

impl TryFrom<u8> for ChatSubType {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, u8> {
        match value {
            0x00 => Ok(Self::Post),
            0x01 => Ok(Self::Edit),
            0x02 => Ok(Self::Remove),
            other => Err(other),
        }
    }
}

/// Rate bucket key of a `Chat` packet: `[iid][sub][channel: u64]` → one budget per channel.
const CHANNEL_KEY: &[(usize, usize)] = &[(0, 10)];

/// Current time in Unix milliseconds.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

pub async fn handle(packet: Packet) {
    // One packet carries both families: the operation byte tells a message from a channel operation.
    let operation = packet.payload.get(1).copied().unwrap_or(0);

    if crate::handlers::chat_channel::is_channel_op(operation) {
        crate::handlers::chat_channel::handle(packet).await;
        return;
    }

    let state = &packet.state;
    let client_id = packet.client_id();
    let payload = packet.payload.clone();
    let mut r = PacketReader::new(payload);

    let iid = r.read_u8();

    let sub_type = match ChatSubType::try_from(r.read_u8()) {
        Ok(sub_type) => sub_type,
        Err(value) => {
            debug!("[Chat] unknown sub_type 0x{:02X}", value);
            return;
        }
    };

    // Meter per channel (`[iid][sub][channel]`) before any lookup, at the room TPS.
    if !crate::rate::check(state, client_id, crate::rate::key(&packet, CHANNEL_KEY)) {
        return;
    }

    let inst_arc = match state.instances.get(iid) {
        Some(arc) => arc,
        None => {
            debug!("[Chat] unknown instance {}", iid);
            return;
        }
    };

    let (self_player_id, privileged) = {
        let inst = inst_arc.read();
        match inst.get_players().iter().find(|p| p.client_id == client_id) {
            Some(player) if player.is_ready() => (player.id, player.has_privilege()),
            _ => {
                debug!("[Chat] not-ready player from client {}", client_id);
                return;
            }
        }
    };

    match sub_type {
        ChatSubType::Post => handle_post(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChatSubType::Edit => {
            handle_edit(&packet, &inst_arc, client_id, iid, self_player_id, &mut r)
        }
        ChatSubType::Remove => {
            handle_remove(&packet, &inst_arc, iid, self_player_id, privileged, &mut r)
        }
    }
}

fn handle_post(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    sender: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();

    let text = match read_text(r, packet.client_id(), "Post") {
        Some(text) => text,
        None => return,
    };

    if !inst_arc.read().chat.is_member(channel, sender) {
        debug!(
            "[Chat::Post] player {} does not belong to channel {}",
            sender, channel
        );
        return;
    }

    let message = inst_arc.write().chat.post(channel, sender, text, now_ms());

    push(
        packet,
        inst_arc,
        message_packet(iid, ChatSubType::Post, &message),
    );
}

fn handle_edit(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    client_id: u16,
    iid: u8,
    author: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let message_id = r.read_u64();

    if inst_arc.read().chat.sender(channel, message_id) != Some(author) {
        debug!(
            "[Chat::Edit] message {} is not owned by player {}",
            message_id, author
        );
        return;
    }

    if !inst_arc.read().chat.is_member(channel, author) {
        return;
    }

    let text = match read_text(r, client_id, "Edit") {
        Some(text) => text,
        None => return,
    };

    let edited = inst_arc
        .write()
        .chat
        .edit(channel, message_id, text, now_ms());

    if let Some(message) = edited {
        push(
            packet,
            inst_arc,
            message_packet(iid, ChatSubType::Edit, &message),
        );
    }
}

fn handle_remove(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    requester: u32,
    privileged: bool,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let message_id = r.read_u64();

    match inst_arc.read().chat.sender(channel, message_id) {
        Some(author) if author == requester => {}
        Some(_) if privileged => {}
        _ => {
            debug!(
                "[Chat::Remove] message {} cannot be removed by player {}",
                message_id, requester
            );
            return;
        }
    }

    if !inst_arc.read().chat.is_member(channel, requester) {
        return;
    }

    if inst_arc.write().chat.remove(channel, message_id).is_none() {
        return;
    }

    let encoded = {
        let mut w = PacketWriter::new();
        w.write_u8(iid);
        w.write_u8(ChatSubType::Remove as u8);
        w.write_u64(channel);
        w.write_u64(message_id);
        encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
    };

    push(packet, inst_arc, encoded);
}

/// Broadcast of a whole message, for a post and for an edit.
fn message_packet(iid: u8, sub_type: ChatSubType, message: &ChatMessage) -> bytes::Bytes {
    let mut w = PacketWriter::new();
    w.write_u8(iid);
    w.write_u8(sub_type as u8);
    w.write_u64(message.channel);
    w.write_u64(message.id);
    w.write_u32(message.sender);
    w.write_i64(message.created);
    w.write_i64(message.updated);
    w.write_string(&message.text);
    encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
}

/// Reads a message body, refusing an empty or oversized one.
fn read_text(r: &mut PacketReader, client_id: u16, operation: &str) -> Option<String> {
    let text = match r.read_string() {
        Some(text) => text,
        None => {
            debug!(
                "[Chat::{}] malformed text from client {}",
                operation, client_id
            );
            return None;
        }
    };

    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        debug!(
            "[Chat::{}] refused text of {} bytes from client {}",
            operation,
            text.len(),
            client_id
        );
        return None;
    }

    Some(text)
}

/// Sends an encoded broadcast to every ready player of the instance, its author included: the relay
/// stored the message, so its copy is the one every reader shows.
fn push(packet: &Packet, inst_arc: &parking_lot::RwLock<Instance>, encoded: bytes::Bytes) {
    let recipients: Vec<u16> = {
        let inst = inst_arc.read();
        inst.get_players()
            .iter()
            .filter(|p| p.is_ready())
            .map(|p| p.client_id)
            .collect()
    };

    for cid in recipients {
        if let Some(arc) = packet.state.clients.get(cid) {
            arc.read().try_push(encoded.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_types_round_trip() {
        for value in [0x00u8, 0x01, 0x02] {
            assert_eq!(ChatSubType::try_from(value).unwrap() as u8, value);
        }

        assert!(ChatSubType::try_from(0x03).is_err());
    }

    #[test]
    fn the_channel_is_part_of_the_rate_key() {
        // [iid][sub][channel: u64] = 10 bytes.
        assert_eq!(CHANNEL_KEY, &[(0, 10)][..]);
    }
}
