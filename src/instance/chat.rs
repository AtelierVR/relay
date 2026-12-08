//! Chat of an instance: the channels players post in, with their members and the messages the relay
//! keeps.
//!
//! A channel is identified by the unsigned CRC-64 of its name, computed by the client (`0` is the
//! general channel every player belongs to): the relay only routes that value, it never hashes a
//! name itself. The general channel has no explicit member list — every ready player is in it — and
//! its owner is `0`, the instance master. Any other channel belongs to the player who created it,
//! and exists as long as it has members.
//!
//! The relay is the authority: it stamps the identifier and the dates of every message, so a client
//! cannot pick an id another message already uses nor backdate one. Messages are ordered by
//! `created` — the registry cap forgets the oldest of the instance — and an edit only moves
//! `updated`: `created != updated` is how a reader knows a message was edited.

use std::collections::{HashMap, HashSet};

use crate::utils::hashing::{hash_password, verify_password};

/// Identifier of the channel every player belongs to.
pub const GENERAL_CHANNEL: u64 = 0;

/// Display of the general channel, which has no creator to name it.
const GENERAL_DISPLAY: &str = "General";

/// Owner of the general channel: the instance master.
///
/// It is not stored on the channel but resolved from the instance (`Instance::get_master`) when the
/// channel is described, because the master changes when it leaves; `0` is the "no master yet"
/// fallback of the registry, which only the handler knows how to replace.
pub const GENERAL_OWNER: u32 = 0;

/// Highest number of chat messages the relay keeps per instance.
///
/// Past that, the oldest message is forgotten: the registry has to stay bounded, and it is what an
/// edit or a removal of an older message will then be refused against.
pub const MAX_TRACKED_CHAT_MESSAGES: usize = 4096;

/// How a player may join a channel.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatAccess {
    /// Anyone may join.
    Open = 0x00,
    /// Only the players a member invited may join.
    Invite = 0x01,
    /// A player asks, the owner approves.
    Request = 0x02,
    /// Joining needs the password given at creation.
    Password = 0x03,
}

impl TryFrom<u8> for ChatAccess {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, u8> {
        match value {
            0x00 => Ok(Self::Open),
            0x01 => Ok(Self::Invite),
            0x02 => Ok(Self::Request),
            0x03 => Ok(Self::Password),
            other => Err(other),
        }
    }
}

/// Why a channel operation was refused.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatError {
    /// No channel with that identifier.
    NotFound = 0x00,
    /// A channel with that identifier already exists.
    Exists = 0x01,
    /// The player may not do that.
    Access = 0x02,
    /// Wrong password.
    Password = 0x03,
    /// Only the owner (or a privileged player) may do that.
    Owner = 0x04,
    /// The player is already a member.
    AlreadyMember = 0x05,
    /// The request does not make sense for that channel.
    Invalid = 0x06,
}

/// A message of a chat channel, as the relay keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Identifier given by the relay, unique for the whole instance.
    pub id: u64,
    /// Channel it was posted on (the CRC-64 the client computed).
    pub channel: u64,
    /// Player who posted it, as resolved from the connection.
    pub sender: u32,
    /// Time the relay received it, in Unix milliseconds.
    pub created: i64,
    /// Time of its last edit, equal to `created` until it is edited.
    pub updated: i64,
    /// Body of the message.
    pub text: String,
}

impl ChatMessage {
    /// Whether the message was edited since it was posted.
    pub fn is_edited(&self) -> bool {
        self.created != self.updated
    }
}

/// One chat channel of an instance: who belongs to it, how to join it and the messages it holds.
#[derive(Debug)]
pub struct ChatChannel {
    /// Channel identifier; `0` is the general channel.
    pub id: u64,
    /// Name the creator gave it (or [`GENERAL_DISPLAY`]).
    pub display: String,
    /// Player who created it; `0` (the master) for the general channel.
    pub owner: u32,
    /// How a player may join.
    pub access: ChatAccess,
    /// Hash of the password, if any.
    password_hash: Option<String>,
    /// Members, in the order they joined (the first one takes the channel over when the owner leaves).
    members: Vec<u32>,
    /// Players a member invited, waiting for them to join.
    invites: HashSet<u32>,
    /// Players asking to join a [`ChatAccess::Request`] channel.
    requests: Vec<u32>,
    messages: HashMap<u64, ChatMessage>,
}

impl ChatChannel {
    pub fn new(
        id: u64,
        display: String,
        owner: u32,
        access: ChatAccess,
        password_hash: Option<String>,
    ) -> Self {
        Self {
            id,
            display,
            owner,
            access,
            password_hash,
            members: Vec::new(),
            invites: HashSet::new(),
            requests: Vec::new(),
            messages: HashMap::new(),
        }
    }

    /// The general channel: open, owned by the master, with no explicit member list.
    pub fn general() -> Self {
        Self::new(
            GENERAL_CHANNEL,
            GENERAL_DISPLAY.to_string(),
            GENERAL_OWNER,
            ChatAccess::Open,
            None,
        )
    }

    pub fn is_general(&self) -> bool {
        self.id == GENERAL_CHANNEL
    }

    pub fn members(&self) -> &[u32] {
        &self.members
    }

    pub fn requests(&self) -> &[u32] {
        &self.requests
    }

    pub fn is_member(&self, player: u32) -> bool {
        self.is_general() || self.members.contains(&player)
    }

    pub fn add_member(&mut self, player: u32) {
        if !self.members.contains(&player) {
            self.members.push(player);
        }

        self.invites.remove(&player);
        self.requests.retain(|request| *request != player);
    }

    /// Removes a member; returns `false` when it was not one.
    pub fn remove_member(&mut self, player: u32) -> bool {
        let position = self.members.iter().position(|member| *member == player);

        match position {
            Some(position) => {
                self.members.remove(position);
                true
            }
            None => false,
        }
    }

    pub fn is_invited(&self, player: u32) -> bool {
        self.invites.contains(&player)
    }

    pub fn invite(&mut self, player: u32) {
        if !self.is_member(player) {
            self.invites.insert(player);
        }
    }

    pub fn take_invite(&mut self, player: u32) -> bool {
        self.invites.remove(&player)
    }

    /// Records a join request; returns `false` when it was already pending.
    pub fn request(&mut self, player: u32) -> bool {
        if self.requests.contains(&player) {
            return false;
        }

        self.requests.push(player);
        true
    }

    pub fn take_request(&mut self, player: u32) -> bool {
        let position = self.requests.iter().position(|request| *request == player);

        match position {
            Some(position) => {
                self.requests.remove(position);
                true
            }
            None => false,
        }
    }

    /// Forgets everything that waits for a player (an invitation, a join request).
    fn forget_player(&mut self, player: u32) {
        self.invites.remove(&player);
        self.requests.retain(|request| *request != player);
    }

    pub fn verify_password(&self, raw: &str) -> bool {
        match &self.password_hash {
            None => true,
            Some(hash) => verify_password(raw, hash),
        }
    }

    /// Takes the channel over when its owner left: the oldest remaining member becomes the owner.
    fn transfer_ownership(&mut self) {
        if let Some(next) = self.members.first().copied() {
            self.owner = next;
        }
    }

    pub fn get(&self, message_id: u64) -> Option<&ChatMessage> {
        self.messages.get(&message_id)
    }

    fn get_mut(&mut self, message_id: u64) -> Option<&mut ChatMessage> {
        self.messages.get_mut(&message_id)
    }

    fn insert(&mut self, message: ChatMessage) {
        self.messages.insert(message.id, message);
    }

    fn remove_message(&mut self, message_id: u64) -> Option<ChatMessage> {
        self.messages.remove(&message_id)
    }

    /// Oldest message of the channel, by its creation date.
    pub fn oldest(&self) -> Option<&ChatMessage> {
        self.messages
            .values()
            .min_by_key(|message| (message.created, message.id))
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

/// Every chat channel of an instance.
#[derive(Debug)]
pub struct ChatChannels {
    channels: HashMap<u64, ChatChannel>,
    /// Last identifier handed out; ids start at 1 (0 is never a message).
    next_id: u64,
    /// Number of messages kept across every channel.
    count: usize,
}

impl Default for ChatChannels {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatChannels {
    pub fn new() -> Self {
        let mut channels = HashMap::new();
        channels.insert(GENERAL_CHANNEL, ChatChannel::general());

        Self {
            channels,
            next_id: 0,
            count: 0,
        }
    }

    /// Channel with the given identifier, or `None` when it does not exist.
    pub fn channel(&self, channel_id: u64) -> Option<&ChatChannel> {
        self.channels.get(&channel_id)
    }

    /// Channels known by the relay, the general one included.
    pub fn list(&self) -> impl Iterator<Item = &ChatChannel> {
        self.channels.values()
    }

    /// Whether a player belongs to a channel; every player belongs to the general one.
    pub fn is_member(&self, channel: u64, player: u32) -> bool {
        channel == GENERAL_CHANNEL
            || self
                .channels
                .get(&channel)
                .is_some_and(|channel| channel.is_member(player))
    }

    /// Creates a channel, the creator becoming its owner and first member.
    pub fn create(
        &mut self,
        id: u64,
        display: String,
        owner: u32,
        access: ChatAccess,
        password: &str,
    ) -> Result<(), ChatError> {
        if id == GENERAL_CHANNEL || self.channels.contains_key(&id) {
            return Err(ChatError::Exists);
        }

        let display = display.trim().to_string();

        if display.is_empty() {
            return Err(ChatError::Invalid);
        }

        let password_hash = match access {
            ChatAccess::Password if password.is_empty() => return Err(ChatError::Invalid),
            ChatAccess::Password => Some(hash_password(password).expect("argon2 hash failed")),
            _ => None,
        };

        let mut channel = ChatChannel::new(id, display, owner, access, password_hash);
        channel.add_member(owner);
        self.channels.insert(id, channel);

        Ok(())
    }

    /// Adds a player to a channel, following the access of that channel.
    pub fn join(&mut self, id: u64, player: u32, password: &str) -> Result<(), ChatError> {
        let channel = self.channels.get_mut(&id).ok_or(ChatError::NotFound)?;

        if channel.is_member(player) {
            return Err(ChatError::AlreadyMember);
        }

        match channel.access {
            ChatAccess::Open => {}
            ChatAccess::Password => {
                if !channel.verify_password(password) {
                    return Err(ChatError::Password);
                }
            }
            ChatAccess::Invite => {
                if !channel.take_invite(player) {
                    return Err(ChatError::Access);
                }
            }
            ChatAccess::Request => return Err(ChatError::Access),
        }

        channel.add_member(player);
        Ok(())
    }

    /// Removes a player from a channel; the channel is deleted when it has no member left, and its
    /// ownership moves to the oldest remaining member when its owner leaves.
    pub fn leave(&mut self, id: u64, player: u32) -> Result<(), ChatError> {
        if id == GENERAL_CHANNEL {
            return Err(ChatError::Access);
        }

        let channel = self.channels.get_mut(&id).ok_or(ChatError::NotFound)?;

        if !channel.remove_member(player) {
            return Err(ChatError::Access);
        }

        if channel.members().is_empty() {
            self.drop_channel(id);
        } else if channel.owner == player {
            channel.transfer_ownership();
        }

        Ok(())
    }

    /// Deletes a channel: its owner, or a privileged player of the instance.
    pub fn delete(&mut self, id: u64, requester: u32, privileged: bool) -> Result<(), ChatError> {
        if id == GENERAL_CHANNEL {
            return Err(ChatError::Access);
        }

        let channel = self.channels.get(&id).ok_or(ChatError::NotFound)?;

        if channel.owner != requester && !privileged {
            return Err(ChatError::Owner);
        }

        self.drop_channel(id);
        Ok(())
    }

    /// Lets a member invite a player; the invite waits for the player to join.
    pub fn invite(&mut self, id: u64, requester: u32, target: u32) -> Result<(), ChatError> {
        let channel = self.channels.get_mut(&id).ok_or(ChatError::NotFound)?;

        if !channel.is_member(requester) {
            return Err(ChatError::Access);
        }

        if channel.is_member(target) {
            return Err(ChatError::AlreadyMember);
        }

        channel.invite(target);
        Ok(())
    }

    /// Gives the channel to another member; the general channel belongs to the master.
    pub fn transfer(&mut self, id: u64, requester: u32, target: u32) -> Result<(), ChatError> {
        if id == GENERAL_CHANNEL {
            return Err(ChatError::Access);
        }

        let channel = self.channels.get_mut(&id).ok_or(ChatError::NotFound)?;

        if channel.owner != requester {
            return Err(ChatError::Owner);
        }

        if !channel.is_member(target) {
            return Err(ChatError::NotFound);
        }

        channel.owner = target;
        Ok(())
    }

    /// Removes a player from every channel it belongs to: the oldest remaining member takes a channel
    /// over when the player owned it, and a channel with nobody left is deleted.
    ///
    /// Returns the channels that still exist and lost a member, so their members can be told.
    pub fn leave_all(&mut self, player: u32) -> Vec<u64> {
        let ids: Vec<u64> = self
            .channels
            .keys()
            .copied()
            .filter(|id| *id != GENERAL_CHANNEL)
            .collect();

        let mut changed = Vec::with_capacity(ids.len());

        for id in ids {
            let mut emptied = false;

            if let Some(channel) = self.channels.get_mut(&id) {
                channel.forget_player(player);

                if !channel.remove_member(player) {
                    continue;
                }

                if channel.members().is_empty() {
                    emptied = true;
                } else if channel.owner == player {
                    channel.transfer_ownership();
                }
            }

            if emptied {
                self.drop_channel(id);
            } else {
                changed.push(id);
            }
        }

        changed
    }

    /// Records a request to join a [`ChatAccess::Request`] channel.
    pub fn request(&mut self, id: u64, player: u32) -> Result<(), ChatError> {
        let channel = self.channels.get_mut(&id).ok_or(ChatError::NotFound)?;

        if channel.is_member(player) {
            return Err(ChatError::AlreadyMember);
        }

        if channel.access != ChatAccess::Request {
            return Err(ChatError::Invalid);
        }

        channel.request(player);
        Ok(())
    }

    /// Approves a pending request: the owner adds the player as a member.
    pub fn approve(&mut self, id: u64, requester: u32, target: u32) -> Result<(), ChatError> {
        let channel = self.channels.get_mut(&id).ok_or(ChatError::NotFound)?;

        if channel.owner != requester {
            return Err(ChatError::Owner);
        }

        if !channel.take_request(target) {
            return Err(ChatError::NotFound);
        }

        channel.add_member(target);
        Ok(())
    }

    /// Message of a channel.
    pub fn get(&self, channel: u64, message_id: u64) -> Option<&ChatMessage> {
        self.channels.get(&channel)?.get(message_id)
    }

    /// Sender of a message, or `None` when it is unknown (never posted, or forgotten).
    pub fn sender(&self, channel: u64, message_id: u64) -> Option<u32> {
        self.get(channel, message_id).map(|message| message.sender)
    }

    /// Posts a message: the relay stamps its identifier and its dates.
    pub fn post(&mut self, channel: u64, sender: u32, text: String, now: i64) -> ChatMessage {
        self.next_id += 1;

        let message = ChatMessage {
            id: self.next_id,
            channel,
            sender,
            created: now,
            updated: now,
            text,
        };

        self.channels
            .entry(channel)
            .or_insert_with(|| ChatChannel::new(channel, String::new(), 0, ChatAccess::Open, None))
            .insert(message.clone());

        self.count += 1;
        self.trim();

        message
    }

    /// Replaces the body of a message; only `updated` moves.
    pub fn edit(
        &mut self,
        channel: u64,
        message_id: u64,
        text: String,
        now: i64,
    ) -> Option<ChatMessage> {
        let message = self.channels.get_mut(&channel)?.get_mut(message_id)?;

        message.text = text;
        message.updated = now;

        Some(message.clone())
    }

    /// Removes a message; nothing happens to the channel itself.
    pub fn remove(&mut self, channel: u64, message_id: u64) -> Option<ChatMessage> {
        let message = self
            .channels
            .get_mut(&channel)?
            .remove_message(message_id)?;
        self.count -= 1;
        Some(message)
    }

    /// Number of messages kept across every channel.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Forgets a channel and the messages it holds.
    fn drop_channel(&mut self, id: u64) {
        if let Some(channel) = self.channels.remove(&id) {
            self.count -= channel.len();
        }
    }

    /// Oldest message of the instance, by its creation date.
    fn oldest(&self) -> Option<(u64, u64)> {
        self.channels
            .values()
            .filter_map(|channel| {
                channel
                    .oldest()
                    .map(|message| (channel.id, message.id, message.created))
            })
            .min_by_key(|(_, _, created)| *created)
            .map(|(channel, message, _)| (channel, message))
    }

    /// Forgets the oldest messages until the registry fits its cap.
    fn trim(&mut self) {
        while self.count > MAX_TRACKED_CHAT_MESSAGES {
            let Some((channel, message)) = self.oldest() else {
                break;
            };

            self.remove(channel, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: u32 = 10;
    const GUEST: u32 = 11;

    fn channel(access: ChatAccess, password: &str) -> ChatChannels {
        let mut channels = ChatChannels::new();

        channels
            .create(7, "Team".into(), OWNER, access, password)
            .unwrap();

        channels
    }

    #[test]
    fn general_exists_and_accepts_everybody() {
        let channels = ChatChannels::new();

        assert!(channels.is_member(GENERAL_CHANNEL, 42));
        assert_eq!(channels.channel(GENERAL_CHANNEL).unwrap().owner, 0);
        assert_eq!(
            channels.channel(GENERAL_CHANNEL).unwrap().display,
            "General"
        );
    }

    #[test]
    fn the_creator_owns_the_channel_and_is_its_first_member() {
        let channels = channel(ChatAccess::Open, "");
        let created = channels.channel(7).unwrap();

        assert_eq!(created.owner, OWNER);
        assert_eq!(created.members(), &[OWNER]);
        assert!(!created.is_general());
    }

    #[test]
    fn an_open_channel_is_joined_without_anything() {
        let mut channels = channel(ChatAccess::Open, "");

        assert_eq!(channels.join(7, GUEST, ""), Ok(()));
        assert!(channels.is_member(7, GUEST));
        assert_eq!(channels.join(7, GUEST, ""), Err(ChatError::AlreadyMember));
    }

    #[test]
    fn a_password_channel_refuses_a_wrong_password() {
        let mut channels = channel(ChatAccess::Password, "secret");

        assert_eq!(channels.join(7, GUEST, "nope"), Err(ChatError::Password));
        assert_eq!(channels.join(7, GUEST, "secret"), Ok(()));
        assert!(channels.is_member(7, GUEST));
    }

    #[test]
    fn an_invite_channel_needs_an_invite() {
        let mut channels = channel(ChatAccess::Invite, "");

        assert_eq!(channels.join(7, GUEST, ""), Err(ChatError::Access));
        assert_eq!(channels.invite(7, GUEST, GUEST + 1), Err(ChatError::Access));
        assert_eq!(channels.invite(7, OWNER, GUEST), Ok(()));
        assert_eq!(channels.join(7, GUEST, ""), Ok(()));
    }

    #[test]
    fn a_request_channel_needs_the_owner_approval() {
        let mut channels = channel(ChatAccess::Request, "");

        assert_eq!(channels.join(7, GUEST, ""), Err(ChatError::Access));
        assert_eq!(channels.request(7, GUEST), Ok(()));
        assert_eq!(channels.approve(7, GUEST, GUEST), Err(ChatError::Owner));
        assert_eq!(channels.approve(7, OWNER, GUEST), Ok(()));
        assert!(channels.is_member(7, GUEST));
        assert!(channels.channel(7).unwrap().requests().is_empty());
    }

    #[test]
    fn leaving_the_last_member_deletes_the_channel() {
        let mut channels = channel(ChatAccess::Open, "");

        assert_eq!(channels.leave(7, OWNER), Ok(()));
        assert!(channels.channel(7).is_none());
        assert_eq!(
            channels.leave(GENERAL_CHANNEL, OWNER),
            Err(ChatError::Access)
        );
    }

    #[test]
    fn the_oldest_member_takes_the_channel_over_when_its_owner_leaves() {
        let mut channels = channel(ChatAccess::Open, "");
        channels.join(7, GUEST, "").unwrap();
        channels.join(7, GUEST + 1, "").unwrap();

        channels.leave(7, OWNER).unwrap();

        assert_eq!(channels.channel(7).unwrap().owner, GUEST);
    }

    #[test]
    fn only_the_owner_or_a_privileged_player_deletes_a_channel() {
        let mut channels = channel(ChatAccess::Open, "");
        channels.join(7, GUEST, "").unwrap();

        assert_eq!(channels.delete(7, GUEST, false), Err(ChatError::Owner));
        assert_eq!(
            channels.delete(GENERAL_CHANNEL, OWNER, true),
            Err(ChatError::Access)
        );
        assert_eq!(channels.delete(7, GUEST, true), Ok(()));
        assert!(channels.channel(7).is_none());
    }

    #[test]
    fn the_owner_can_give_the_channel_to_a_member() {
        let mut channels = channel(ChatAccess::Open, "");
        channels.join(7, GUEST, "").unwrap();

        assert_eq!(channels.transfer(7, GUEST, OWNER), Err(ChatError::Owner));
        assert_eq!(
            channels.transfer(GENERAL_CHANNEL, OWNER, GUEST),
            Err(ChatError::Access)
        );
        assert_eq!(
            channels.transfer(7, OWNER, GUEST + 1),
            Err(ChatError::NotFound)
        );
        assert_eq!(channels.transfer(7, OWNER, GUEST), Ok(()));
        assert_eq!(channels.channel(7).unwrap().owner, GUEST);
    }

    #[test]
    fn a_player_leaving_the_room_is_removed_everywhere() {
        let mut channels = channel(ChatAccess::Open, "");
        channels.join(7, GUEST, "").unwrap();
        channels.join(7, GUEST + 1, "").unwrap();

        let changed = channels.leave_all(OWNER);

        assert_eq!(changed, vec![7]);
        assert_eq!(channels.channel(7).unwrap().owner, GUEST);
        assert!(channels.is_member(7, GUEST));
    }

    #[test]
    fn a_channel_with_nobody_left_is_deleted_when_its_last_member_goes() {
        let mut channels = channel(ChatAccess::Open, "");

        let changed = channels.leave_all(OWNER);

        assert!(changed.is_empty());
        assert!(channels.channel(7).is_none());
        assert!(channels.channel(GENERAL_CHANNEL).is_some());
    }

    #[test]
    fn a_post_is_stamped_by_the_relay() {
        let mut channels = ChatChannels::new();

        let first = channels.post(GENERAL_CHANNEL, OWNER, "hello".into(), 1_000);
        let second = channels.post(GENERAL_CHANNEL, GUEST, "hi".into(), 1_001);

        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);
        assert_eq!(first.created, 1_000);
        assert_eq!(first.updated, first.created);
        assert!(!first.is_edited());
        assert_eq!(channels.sender(GENERAL_CHANNEL, first.id), Some(OWNER));
        assert_eq!(channels.len(), 2);
    }

    #[test]
    fn an_edit_only_moves_updated() {
        let mut channels = ChatChannels::new();
        let message = channels.post(GENERAL_CHANNEL, OWNER, "hello".into(), 1_000);

        let edited = channels
            .edit(GENERAL_CHANNEL, message.id, "hello!".into(), 2_000)
            .unwrap();

        assert_eq!(edited.created, 1_000);
        assert_eq!(edited.updated, 2_000);
        assert!(edited.is_edited());
        assert_eq!(edited.sender, OWNER);
    }

    #[test]
    fn deleting_a_channel_forgets_its_messages() {
        let mut channels = channel(ChatAccess::Open, "");
        channels.post(7, OWNER, "hello".into(), 1_000);

        assert_eq!(channels.len(), 1);

        channels.delete(7, OWNER, false).unwrap();

        assert_eq!(channels.len(), 0);
        assert_eq!(
            channels
                .post(GENERAL_CHANNEL, OWNER, "elsewhere".into(), 2_000)
                .id,
            2
        );
    }

    #[test]
    fn the_cap_evicts_the_oldest_created_message() {
        let mut channels = ChatChannels::new();
        let first = channels.post(GENERAL_CHANNEL, OWNER, "oldest".into(), 0);

        for index in 0..MAX_TRACKED_CHAT_MESSAGES as i64 {
            channels.post(GENERAL_CHANNEL, OWNER, "next".into(), index + 1);
        }

        assert_eq!(channels.len(), MAX_TRACKED_CHAT_MESSAGES);
        assert_eq!(channels.get(GENERAL_CHANNEL, first.id), None);
        assert_eq!(
            channels.channel(GENERAL_CHANNEL).map(ChatChannel::len),
            Some(MAX_TRACKED_CHAT_MESSAGES)
        );
    }
}
