use bytes::Bytes;
use tracing::info;

use crate::{
    handlers::packet::Packet,
    master::messages::EventPlayerLeave,
    player::PlayerStatus,
    proto::{
        buffer::{PacketReader, PacketWriter},
        header::encode_stream_packet,
        packet_type::PacketType,
    },
};

// Re-export AppState for use by other modules (e.g. leave_all_instances callers).
use crate::handlers::context::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum QuitType {
    Normal = 0,
    Timeout = 1,
    ModerationKick = 2,
    VoteKick = 3,
    ConfigurationError = 4,
    UnknownError = 5,
}

impl QuitType {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Normal,
            1 => Self::Timeout,
            2 => Self::ModerationKick,
            3 => Self::VoteKick,
            4 => Self::ConfigurationError,
            5 => Self::UnknownError,
            _ => Self::UnknownError,
        }
    }

    pub fn is_moderation_action(self) -> bool {
        matches!(self, Self::ModerationKick | Self::VoteKick)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Timeout => "timeout",
            Self::ModerationKick => "moderation_kick",
            Self::VoteKick => "vote_kick",
            Self::ConfigurationError => "configuration_error",
            Self::UnknownError => "unknown_error",
        }
    }
}

pub async fn handle(mut packet: Packet) {
    let state = &packet.state;
    let client_id = packet.client_id();
    let uid = packet.uid;
    let payload = packet.payload.clone();

    let mut r = PacketReader::new(payload);

    let iid = r.read_u8();
    let inst_arc = match state.instances.get(iid) {
        Some(a) => a,
        None => {
            packet.reply_raw(make_quit_response(
                uid,
                iid,
                QuitType::UnknownError,
                Some("Instance not found."),
            ));
            return;
        }
    };

    let self_player_id = {
        let inst = inst_arc.read();
        match inst.get_players().iter().find(|p| p.client_id == client_id) {
            Some(p) => p.id,
            None => {
                return packet.reply_raw(make_quit_response(
                    uid,
                    iid,
                    QuitType::UnknownError,
                    Some("You are not in the instance."),
                ))
            }
        }
    };

    let quit_type = QuitType::from_u8(r.read_u8());
    let reason: Option<String> = if r.remaining() > 2 {
        r.read_string()
    } else {
        None
    };

    // Log player leaving with user info
    let user_info = if let Some(arc) = state.clients.get(client_id) {
        let c = arc.read();
        if let Some(u) = &c.user {
            format!("{}@{} (\"{}\")", u.id, u.address, u.display_name)
        } else {
            String::from("(unauthenticated)")
        }
    } else {
        String::from("(unknown)")
    };
    let reason_str = reason.as_deref().unwrap_or("none");
    info!(
        "[Quit] player {} (client {}) left instance {} | user={} type={:?} reason={}",
        self_player_id, client_id, iid, user_info, quit_type, reason_str
    );

    // Collect all other READY players for Leave fanout: (player_id, client_id, has_privilege).
    let others: Vec<(u32, u16, bool)> = {
        let inst = inst_arc.read();
        inst.get_players()
            .iter()
            .filter(|p| p.id != self_player_id && p.status == PlayerStatus::Ready)
            .map(|p| (p.id, p.client_id, p.has_privilege()))
            .collect()
    };

    // Determine whether this player was ready (affects whether we do the Leave fanout).
    let was_ready = {
        let inst = inst_arc.read();
        inst.get_players()
            .iter()
            .find(|p| p.id == self_player_id)
            .map(|p| p.status == PlayerStatus::Ready)
            .unwrap_or(false)
    };

    if was_ready {
        // Send Leave to each other, and send their Leave back to self.
        // C#: `allMessage = other.HasPrivilege` for client-initiated quits.
        for (other_player_id, other_cid, other_has_priv) in &others {
            // Privileged receivers see QuitType::Normal; others see the real type.
            let type_for_other = if *other_has_priv || quit_type == QuitType::Normal {
                QuitType::Normal
            } else {
                quit_type
            };
            // For moderation actions, privileged receivers also get [by_id: u32] + reason.
            let by_id = if *other_has_priv && quit_type.is_moderation_action() {
                Some(self_player_id)
            } else {
                None
            };
            let reason_to_send = if by_id.is_some() {
                reason.as_deref()
            } else {
                None
            };
            let leave_to_other =
                build_leave(iid, self_player_id, type_for_other, by_id, reason_to_send);
            if let Some(arc) = state.clients.get(*other_cid) {
                arc.read().try_push(leave_to_other);
            }

            // Message sent to self about each other leaving.
            let leave_to_self = build_leave(iid, *other_player_id, QuitType::Normal, None, None);
            if let Some(arc) = state.clients.get(client_id) {
                arc.read().try_push(leave_to_self);
            }
        }
    }

    // Remove player from instance.
    {
        let mut inst = inst_arc.write();
        inst.remove_player(self_player_id);
    }

    // The chat channels lose the player: its channels change hands, or disappear.
    super::chat_channel::on_player_left(state, &inst_arc, iid, self_player_id);

    // The entities it owned fall back to the instance master.
    super::entities::reassign_ownership(state, iid);
    broadcast_master(state, iid, &inst_arc);

    // Notify node of player leaving.
    let _ = state.master.emit(
        "player_leave",
        EventPlayerLeave {
            player_id: self_player_id,
            internal_id: iid,
            kind: quit_type.as_str().to_string(),
            reason: reason.as_deref().unwrap_or_default().to_string(),
        },
    );

    packet.reply_raw(make_quit_response(uid, iid, quit_type, reason.as_deref()));
}

/// Push the flags of the player holding the authority to the room.
///
/// A player that leaves can be the master, in which case the instance hands the authority over
/// (`Instance::remove_player`): no other message carries the player flags, so the clients only learn the
/// new master from this update.
fn broadcast_master(state: &AppState, iid: u8, inst_arc: &crate::instance::ArcInstance) {
    let master = inst_arc.read().get_master().map(|p| p.id);

    if let Some(player_id) = master {
        super::player_update::broadcast_flags(state, iid, inst_arc, player_id);
    }
}

fn build_leave(
    iid: u8,
    player_id: u32,
    quit_type: QuitType,
    by_id: Option<u32>,
    reason: Option<&str>,
) -> Bytes {
    let mut w = PacketWriter::new();
    w.write_u8(iid);
    w.write_u8(quit_type as u8);
    w.write_u32(player_id);
    // C#: privileged receivers get [by_id: u32] (and optional reason) for moderation actions.
    if let Some(by) = by_id {
        w.write_u32(by);
        if let Some(r) = reason {
            w.write_string(r);
        }
    }
    encode_stream_packet(0, PacketType::Leave, w.finish().as_ref())
}

/// Remove a client from all instances they are in, broadcasting `Leave` to remaining players.
/// Called on explicit `Disconnect` packet and on QUIC connection close.
pub fn leave_all_instances(state: &AppState, client_id: u16) {
    let mut entries: Vec<(u8, u32, bool)> = Vec::new();
    state.instances.for_each(|iid, inst_arc| {
        let inst = inst_arc.read();
        if let Some(p) = inst.get_players().iter().find(|p| p.client_id == client_id) {
            entries.push((iid, p.id, p.is_ready()));
        }
    });

    for (iid, player_id, was_ready) in entries {
        let inst_arc = match state.instances.get(iid) {
            Some(a) => a,
            None => continue,
        };

        if was_ready {
            let others: Vec<u16> = {
                let inst = inst_arc.read();
                inst.get_players()
                    .iter()
                    .filter(|p| p.id != player_id && p.is_ready())
                    .map(|p| p.client_id)
                    .collect()
            };
            let leave = build_leave(iid, player_id, QuitType::Normal, None, None);
            for other_cid in others {
                if let Some(arc) = state.clients.get(other_cid) {
                    arc.read().try_push(leave.clone());
                }
            }
        }

        inst_arc.write().remove_player(player_id);

        // The chat channels lose the player: its channels change hands, or disappear.
        super::chat_channel::on_player_left(state, &inst_arc, iid, player_id);

        // The entities it owned fall back to the instance master.
        super::entities::reassign_ownership(state, iid);
        broadcast_master(state, iid, &inst_arc);

        // Notify node of player leaving (leave_all path, e.g. on disconnect).
        let _ = state.master.emit(
            "player_leave",
            EventPlayerLeave {
                player_id,
                internal_id: iid,
                kind: "normal".to_string(),
                reason: String::new(),
            },
        );
    }

    // The client is roomless: its rate budget must follow.
    if let Some(arc) = state.clients.get(client_id) {
        let mut c = arc.write();
        c.room = None;
        crate::rate::reset(&mut c);
    }
}

fn make_quit_response(uid: u16, iid: u8, quit_type: QuitType, reason: Option<&str>) -> Bytes {
    let mut w = PacketWriter::new();
    w.write_u8(iid);
    w.write_u8(quit_type as u8);
    if let Some(r) = reason {
        w.write_string(r);
    }
    encode_stream_packet(uid, PacketType::Quit, w.finish().as_ref())
}
