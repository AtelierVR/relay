/// Chat channel handler — listing, creating, joining, leaving and removing channels, with invites and
/// join requests.
///
/// A channel is identified by the unsigned CRC-64 of its name, which the client computes; the relay
/// only routes that value. `0` is the general channel: every ready player is in it, it cannot be
/// left nor removed, and its owner is `0`, the instance master. Any other channel is owned by the
/// player who created it and exists as long as it has members.
///
/// Request:  [iid][op: u8][args…]
///   List     0x00 —
///   Create   0x01 [channel: u64][access: u8][display: string][password: string]
///   Join     0x02 [channel: u64][password: string]
///   Leave    0x03 [channel: u64]
///   Delete   0x04 [channel: u64]
///   Invite   0x05 [channel: u64][player: u32]
///   Request  0x06 [channel: u64]
///   Approve  0x07 [channel: u64][player: u32]
///   Info     0x08 [channel: u64]
///
/// Broadcast: [iid][op: u8][args…]
///   Channel   0x80 [channel: u64][display: string][owner: u32][access: u8][count: u16][ids…]
///   Channels  0x81 [count: u16] then, per channel,
///                [channel: u64][display: string][owner: u32][access: u8][count: u16]
///   Left      0x82 [channel: u64]
///   Deleted   0x83 [channel: u64]
///   Invited   0x84 [channel: u64]
///   Requested 0x85 [channel: u64][player: u32]
///   Denied    0x86 [channel: u64][reason: u8]
use tracing::debug;

use crate::{
    handlers::packet::Packet,
    instance::chat::{ChatAccess, ChatChannel, ChatError, GENERAL_CHANNEL, GENERAL_OWNER},
    instance::instance::Instance,
    proto::{
        buffer::{PacketReader, PacketWriter},
        header::encode_stream_packet,
        packet_type::PacketType,
    },
};

/// Operations of the chat channels, carried by the `Chat` packet: the message sub-types take
/// `0x00`–`0x0F`, so the channel operations start at `0x10`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOp {
    List = 0x10,
    Create = 0x11,
    Join = 0x12,
    Leave = 0x13,
    Delete = 0x14,
    Invite = 0x15,
    Request = 0x16,
    Approve = 0x17,
    Info = 0x18,
    Transfer = 0x19,

    Channel = 0x80,
    Channels = 0x81,
    Left = 0x82,
    Deleted = 0x83,
    Invited = 0x84,
    Requested = 0x85,
    Denied = 0x86,
}

/// Whether an operation byte of the `Chat` packet belongs to the channels instead of the messages.
#[inline]
pub fn is_channel_op(op: u8) -> bool {
    op >= ChannelOp::List as u8
}

impl TryFrom<u8> for ChannelOp {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, u8> {
        match value {
            0x10 => Ok(Self::List),
            0x11 => Ok(Self::Create),
            0x12 => Ok(Self::Join),
            0x13 => Ok(Self::Leave),
            0x14 => Ok(Self::Delete),
            0x15 => Ok(Self::Invite),
            0x16 => Ok(Self::Request),
            0x17 => Ok(Self::Approve),
            0x18 => Ok(Self::Info),
            0x19 => Ok(Self::Transfer),
            0x80 => Ok(Self::Channel),
            0x81 => Ok(Self::Channels),
            0x82 => Ok(Self::Left),
            0x83 => Ok(Self::Deleted),
            0x84 => Ok(Self::Invited),
            0x85 => Ok(Self::Requested),
            0x86 => Ok(Self::Denied),
            other => Err(other),
        }
    }
}

/// Rate bucket key: `[iid][op]` → one budget per operation.
const OP_KEY: &[(usize, usize)] = &[(0, 2)];

pub async fn handle(packet: Packet) {
    let state = &packet.state;
    let client_id = packet.client_id();
    let payload = packet.payload.clone();
    let mut r = PacketReader::new(payload);

    let iid = r.read_u8();

    let op = match ChannelOp::try_from(r.read_u8()) {
        Ok(op) => op,
        Err(value) => {
            debug!("[ChatChannel] unknown op 0x{:02X}", value);
            return;
        }
    };

    if !crate::rate::check(state, client_id, crate::rate::key(&packet, OP_KEY)) {
        return;
    }

    let inst_arc = match state.instances.get(iid) {
        Some(arc) => arc,
        None => {
            debug!("[ChatChannel] unknown instance {}", iid);
            return;
        }
    };

    let (self_player_id, privileged) = {
        let inst = inst_arc.read();
        match inst.get_players().iter().find(|p| p.client_id == client_id) {
            Some(player) if player.is_ready() => (player.id, player.has_privilege()),
            _ => {
                debug!("[ChatChannel] not-ready player from client {}", client_id);
                return;
            }
        }
    };

    match op {
        ChannelOp::List => list(&packet, &inst_arc, iid, self_player_id),
        ChannelOp::Create => create(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Join => join(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Leave => leave(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Delete => delete(&packet, &inst_arc, iid, self_player_id, privileged, &mut r),
        ChannelOp::Invite => invite(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Request => request(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Approve => approve(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Info => info(&packet, &inst_arc, iid, self_player_id, &mut r),
        ChannelOp::Transfer => transfer(&packet, &inst_arc, iid, self_player_id, &mut r),

        // Server-only operations.
        ChannelOp::Channel
        | ChannelOp::Channels
        | ChannelOp::Left
        | ChannelOp::Deleted
        | ChannelOp::Invited
        | ChannelOp::Requested
        | ChannelOp::Denied => {
            debug!(
                "[ChatChannel] player {}: server-only op {:?}",
                self_player_id, op
            );
        }
    }
}

fn list(packet: &Packet, inst_arc: &parking_lot::RwLock<Instance>, iid: u8, reader: u32) {
    let encoded = {
        let inst = inst_arc.read();
        let ready = ready_members(&inst);

        let mut channels: Vec<&ChatChannel> = inst.chat.list().collect();
        channels.sort_by_key(|channel| channel.id);

        let mut w = PacketWriter::new();
        w.write_u8(iid);
        w.write_u8(ChannelOp::Channels as u8);
        w.write_u16(channels.len().min(u16::MAX as usize) as u16);

        for channel in channels {
            w.write_u64(channel.id);
            w.write_string(&channel.display);
            w.write_u32(owner_of(&inst, channel));
            w.write_u8(channel.access as u8);
            w.write_u16(member_count(channel, &ready) as u16);
        }

        encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
    };

    push_to_player(packet, iid, reader, encoded);
}

fn create(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();

    let access = match ChatAccess::try_from(r.read_u8()) {
        Ok(access) => access,
        Err(value) => {
            debug!("[ChatChannel::Create] unknown access 0x{:02X}", value);
            return;
        }
    };

    let display = r.read_string().unwrap_or_default();
    let password = r.read_string().unwrap_or_default();

    let result = inst_arc
        .write()
        .chat
        .create(channel, display, player, access, &password);

    answer(packet, inst_arc, iid, player, channel, result);
}

fn join(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let password = r.read_string().unwrap_or_default();

    let result = inst_arc.write().chat.join(channel, player, &password);

    answer(packet, inst_arc, iid, player, channel, result);
}

fn leave(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();

    match inst_arc.write().chat.leave(channel, player) {
        Ok(()) => {
            push_to_player(packet, iid, player, left_packet(iid, channel));

            if inst_arc.read().chat.channel(channel).is_some() {
                push_to_members(packet, inst_arc, iid, channel);
            }
        }
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

fn delete(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    privileged: bool,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let members = members_of(inst_arc, channel);

    match inst_arc.write().chat.delete(channel, player, privileged) {
        Ok(()) => {
            let encoded = {
                let mut w = PacketWriter::new();
                w.write_u8(iid);
                w.write_u8(ChannelOp::Deleted as u8);
                w.write_u64(channel);
                encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
            };

            for member in members {
                push_to_player(packet, iid, member, encoded.clone());
            }
        }
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

fn invite(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let target = r.read_u32();

    match inst_arc.write().chat.invite(channel, player, target) {
        Ok(()) => {
            let encoded = {
                let mut w = PacketWriter::new();
                w.write_u8(iid);
                w.write_u8(ChannelOp::Invited as u8);
                w.write_u64(channel);
                encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
            };

            push_to_player(packet, iid, target, encoded);
            push_to_player(packet, iid, player, channel_packet(iid, inst_arc, channel));
        }
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

fn request(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();

    let owner = inst_arc
        .read()
        .chat
        .channel(channel)
        .map(|record| record.owner);

    match inst_arc.write().chat.request(channel, player) {
        Ok(()) => {
            let Some(owner) = owner else {
                return;
            };

            let encoded = {
                let mut w = PacketWriter::new();
                w.write_u8(iid);
                w.write_u8(ChannelOp::Requested as u8);
                w.write_u64(channel);
                w.write_u32(player);
                encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
            };

            push_to_player(packet, iid, owner, encoded);
        }
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

fn approve(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let target = r.read_u32();

    match inst_arc.write().chat.approve(channel, player, target) {
        Ok(()) => {
            push_to_player(packet, iid, target, channel_packet(iid, inst_arc, channel));
            push_to_members(packet, inst_arc, iid, channel);
        }
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

fn info(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    reader: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();

    if !inst_arc.read().chat.is_member(channel, reader) {
        push_to_player(
            packet,
            iid,
            reader,
            denied_packet(iid, channel, ChatError::Access),
        );
        return;
    }

    push_to_player(packet, iid, reader, channel_packet(iid, inst_arc, channel));
}

fn transfer(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    r: &mut PacketReader,
) {
    let channel = r.read_u64();
    let target = r.read_u32();

    match inst_arc.write().chat.transfer(channel, player, target) {
        Ok(()) => push_to_members(packet, inst_arc, iid, channel),
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

/// Removes a player from every channel of the instance it leaves: the oldest remaining member takes
/// a channel over when it was the owner, a channel with nobody left is deleted, and the members of
/// the channels that survive are told.
pub fn on_player_left(
    state: &crate::handlers::context::AppState,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
) {
    let changed = inst_arc.write().chat.leave_all(player);

    for channel in changed {
        let members = members_of(inst_arc, channel);
        let encoded = channel_packet(iid, inst_arc, channel);

        for member in members {
            push_to_player_state(state, iid, member, encoded.clone());
        }
    }
}

/// Answers a channel operation: the channel when it worked, the reason when it did not.
fn answer(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    player: u32,
    channel: u64,
    result: Result<(), ChatError>,
) {
    match result {
        Ok(()) => {
            push_to_player(packet, iid, player, channel_packet(iid, inst_arc, channel));
            push_to_members(packet, inst_arc, iid, channel);
        }
        Err(error) => push_to_player(packet, iid, player, denied_packet(iid, channel, error)),
    }
}

/// Encodes a channel with its members.
fn channel_packet(iid: u8, inst_arc: &parking_lot::RwLock<Instance>, channel: u64) -> bytes::Bytes {
    let inst = inst_arc.read();
    let members = members_locked(&inst, channel);

    let mut w = PacketWriter::new();
    w.write_u8(iid);
    w.write_u8(ChannelOp::Channel as u8);
    w.write_u64(channel);

    match inst.chat.channel(channel) {
        Some(record) => {
            w.write_string(&record.display);
            w.write_u32(owner_of(&inst, record));
            w.write_u8(record.access as u8);
        }
        None => {
            w.write_string("");
            w.write_u32(GENERAL_OWNER);
            w.write_u8(ChatAccess::Open as u8);
        }
    }

    w.write_u16(members.len().min(u16::MAX as usize) as u16);

    for member in members {
        w.write_u32(member);
    }

    encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
}

fn left_packet(iid: u8, channel: u64) -> bytes::Bytes {
    let mut w = PacketWriter::new();
    w.write_u8(iid);
    w.write_u8(ChannelOp::Left as u8);
    w.write_u64(channel);
    encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
}

fn denied_packet(iid: u8, channel: u64, error: ChatError) -> bytes::Bytes {
    let mut w = PacketWriter::new();
    w.write_u8(iid);
    w.write_u8(ChannelOp::Denied as u8);
    w.write_u64(channel);
    w.write_u8(error as u8);
    encode_stream_packet(0, PacketType::Chat, w.finish().as_ref())
}

/// Owner of a channel: the master player for the general one (it changes when the master leaves),
/// the recorded owner for the others.
fn owner_of(inst: &Instance, channel: &ChatChannel) -> u32 {
    if channel.id == GENERAL_CHANNEL {
        inst.get_master()
            .map(|master| master.id)
            .unwrap_or(GENERAL_OWNER)
    } else {
        channel.owner
    }
}

/// Members of a channel, ready players only; the general channel holds every ready player.
fn members_locked(inst: &Instance, channel: u64) -> Vec<u32> {
    let ready = ready_members(inst);

    match inst.chat.channel(channel) {
        Some(_) if channel == GENERAL_CHANNEL => ready,
        Some(record) => {
            let mut members: Vec<u32> = record
                .members()
                .iter()
                .copied()
                .filter(|member| ready.contains(member))
                .collect();

            members.sort_unstable();
            members
        }
        None => Vec::new(),
    }
}

fn members_of(inst_arc: &parking_lot::RwLock<Instance>, channel: u64) -> Vec<u32> {
    let inst = inst_arc.read();
    members_locked(&inst, channel)
}

fn ready_members(inst: &Instance) -> Vec<u32> {
    inst.get_players()
        .iter()
        .filter(|player| player.is_ready())
        .map(|player| player.id)
        .collect()
}

fn member_count(channel: &ChatChannel, ready: &[u32]) -> usize {
    if channel.id == GENERAL_CHANNEL {
        ready.len()
    } else {
        channel
            .members()
            .iter()
            .filter(|member| ready.contains(member))
            .count()
    }
}

/// Sends an encoded broadcast to one player of the instance.
fn push_to_player(packet: &Packet, iid: u8, player: u32, encoded: bytes::Bytes) {
    push_to_player_state(&packet.state, iid, player, encoded);
}

/// Sends an encoded broadcast to one player of the instance, from an application state.
fn push_to_player_state(
    state: &crate::handlers::context::AppState,
    iid: u8,
    player: u32,
    encoded: bytes::Bytes,
) {
    let client_id = {
        let Some(inst_arc) = state.instances.get(iid) else {
            return;
        };

        let inst = inst_arc.read();
        inst.get_player(player).map(|record| record.client_id)
    };

    if let Some(client_id) = client_id {
        if let Some(arc) = state.clients.get(client_id) {
            arc.read().try_push(encoded);
        }
    }
}

/// Sends the current state of a channel to each of its members.
fn push_to_members(
    packet: &Packet,
    inst_arc: &parking_lot::RwLock<Instance>,
    iid: u8,
    channel: u64,
) {
    let members = members_of(inst_arc, channel);

    let encoded = channel_packet(iid, inst_arc, channel);

    for member in members {
        push_to_player(packet, iid, member, encoded.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operations_round_trip() {
        for value in [0x10u8, 0x11, 0x18, 0x19, 0x80, 0x86] {
            assert_eq!(ChannelOp::try_from(value).unwrap() as u8, value);
        }

        assert!(ChannelOp::try_from(0x1A).is_err());
        assert!(ChannelOp::try_from(0x87).is_err());
    }

    #[test]
    fn message_sub_types_are_not_channel_operations() {
        assert!(!is_channel_op(0x00));
        assert!(!is_channel_op(0x02));
        assert!(is_channel_op(0x10));
        assert!(is_channel_op(0x86));
    }

    #[test]
    fn the_operation_is_part_of_the_rate_key() {
        // [iid][op] = 2 bytes.
        assert_eq!(OP_KEY, &[(0, 2)][..]);
    }
}
