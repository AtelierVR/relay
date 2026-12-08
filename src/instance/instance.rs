use parking_lot::RwLock;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::constants::{
    DEFAULT_PROPERTY_RESEND_INTERVAL, DEFAULT_RENDER_ENTITY, DEFAULT_THRESHOLD, DEFAULT_TPS,
};
use crate::handlers::context::AppState;
use crate::player::{Player, PlayerFlags};
use crate::utils::hashing::verify_password;

use super::{
    chat::ChatChannels,
    entities::{Entity, InstanceEntities},
    flags::InstanceFlags,
    user_moderated::UserModerated,
    view_group::ViewGroup,
    world::TravelTarget,
};

/// An ownership request waiting for the answer of a privileged player.
#[derive(Debug)]
pub struct PendingOwnership {
    /// Entity whose ownership is asked.
    pub entity: u32,
    /// Player that asked for it.
    pub requester: u32,
    /// Player that would get the ownership (the requester, unless someone gives it away).
    pub receiver: u32,
    /// When the request is dropped if nobody answered.
    pub expires_at: Instant,
}

/// A relay-hosted instance (a "room" players can enter).
#[derive(Debug)]
pub struct Instance {
    /// Relay-internal unique ID (0–254; 255 = invalid/unassigned).
    pub internal_id: u8,
    /// Master-server assigned instance ID.
    pub master_id: u32,
    /// Feature flags.
    pub flags: InstanceFlags,
    /// Maximum player count (0 = unlimited).
    pub capacity: u16,
    /// Target ticks-per-second for this instance.
    pub tps: u8,
    /// Transform equality threshold (f32 delta).
    pub threshold: f32,
    /// Maximum entity render distance.
    pub render_entity: f32,
    /// Interval in seconds at which clients must re-send unchanged LocalEmit properties.
    /// 0 = feature disabled.
    pub property_resend_interval: u8,
    /// Where clients of this instance must travel to (node-resolved world or self-hosted bundle).
    pub world: TravelTarget,
    /// Argon2-hashed password (only set when `flags` has `USE_PASSWORD`).
    password_hash: Option<String>,
    /// Players currently in this instance.
    players: Vec<Player>,
    /// View-visibility groups.
    view_groups: Vec<ViewGroup>,
    /// Moderation records.
    moderated: Vec<UserModerated>,
    /// Networked entity registry (props, mirrors, ...).
    pub entities: InstanceEntities,
    /// Ownership requests waiting for the answer of a privileged player, by request id.
    pub pending_ownership: HashMap<u16, PendingOwnership>,
    /// Next id handed to an ownership request.
    pub next_ownership_request: u16,
    /// Whether the tick expiring the ownership requests is running for this instance.
    pub ownership_ticking: bool,
    /// Hearing control map: (listener_id, speaker_id, channel_id) → can_hear.
    /// When empty, all players can hear all others. When a key exists, its value is authoritative.
    pub hearing_map: HashMap<(u32, u32, u32), bool>,
    /// Chat channels of the instance, with the messages still editable or removable.
    pub chat: ChatChannels,
    /// Counter for custom view-group IDs (starts at `u32::from(u16::MAX) + 1`).
    next_view_group_id: u32,
    /// Duration of the last tick in milliseconds (for load balancing).
    pub last_tick_duration: f32,
    /// Effective TPS calculated by load balancing (None = not yet calculated).
    effective_tps: Option<u8>,
    /// Effective threshold calculated by load balancing (None = not yet calculated).
    effective_threshold: Option<f32>,
    /// Load balancing enabled override (None = use global config).
    pub load_balancing_enabled: Option<bool>,
    /// Application state for emitting config change events.
    state: Option<Arc<AppState>>,
}

// ── Perf-based TPS helpers ────────────────────────────────────────────────

/// Compute the performance factor (0.0–1.0) from the last tick duration.
///
/// * `tick_duration_ms` — how long the last tick actually took
/// * `tick_budget_ms` — how long the tick is *allowed* to take at base TPS
///   (e.g. 1000/60 ≈ 16.7 ms)
/// * `config.perf_threshold` — fraction of budget below which we consider
///   performance "healthy" (e.g. 0.80 = 80% of budget = 13.3 ms)
fn compute_perf_factor(
    tick_duration_ms: f32,
    tick_budget_ms: f32,
    config: &crate::config::LoadBalancingConfig,
) -> f32 {
    // Guard: no data yet or negligible duration → assume full speed.
    if tick_duration_ms <= 0.0 {
        return 1.0;
    }

    // Ratio: how much of the budget we consumed.
    let usage_ratio = tick_duration_ms / tick_budget_ms;

    if usage_ratio <= config.perf_threshold {
        // Healthy — we're inside the perf budget.
        1.0
    } else if usage_ratio >= 1.0 {
        // Already overshooting the tick budget — heavy reduction.
        // Clamp to a floor so we never go below 25% TPS on perf alone.
        (config.perf_threshold / usage_ratio).max(0.25)
    } else {
        // Between threshold and 100% — linear interpolation from 1.0 → perf_threshold.
        let t = (usage_ratio - config.perf_threshold) / (1.0 - config.perf_threshold);
        1.0 - t * (1.0 - config.perf_threshold)
    }
}

// ── Instance ──────────────────────────────────────────────────────────────

/// A resolved entity of an instance: a player or a networked entity (a player is an entity).
///
/// It derefs to the [`Entity`] record, so `entity.id`, `entity.display`, `entity.transforms`, ...
/// work the same for a player and for a networked entity.
#[derive(Debug)]
pub enum EntityRef<'a> {
    Player(&'a Player),
    Networked(&'a Entity),
}

impl Deref for EntityRef<'_> {
    type Target = Entity;

    fn deref(&self) -> &Entity {
        match self {
            EntityRef::Player(player) => &player.entity,
            EntityRef::Networked(entity) => entity,
        }
    }
}

impl Instance {
    pub fn new(internal_id: u8, master_id: u32, state: Option<Arc<AppState>>) -> Self {
        Self {
            internal_id,
            master_id,
            flags: InstanceFlags::NONE,
            capacity: 0,
            tps: DEFAULT_TPS,
            threshold: DEFAULT_THRESHOLD,
            render_entity: DEFAULT_RENDER_ENTITY,
            property_resend_interval: DEFAULT_PROPERTY_RESEND_INTERVAL,
            world: TravelTarget::default(),
            password_hash: None,
            players: Vec::new(),
            view_groups: Vec::new(),
            moderated: Vec::new(),
            entities: InstanceEntities::new(),
            pending_ownership: HashMap::new(),
            next_ownership_request: 1,
            ownership_ticking: false,
            hearing_map: HashMap::new(),
            chat: ChatChannels::new(),
            next_view_group_id: u32::from(u16::MAX) + 1,
            last_tick_duration: 0.0,
            effective_tps: None,
            effective_threshold: None,
            load_balancing_enabled: None,
            state,
        }
    }

    /// Set the configured TPS, reset effective, and emit event.
    pub fn set_tps(&mut self, value: u8) {
        self.tps = value;
        self.reset_effective_settings();
        self.emit_instance_config();
    }

    /// Set the configured threshold, reset effective, and emit event.
    pub fn set_threshold(&mut self, value: f32) {
        self.threshold = value;
        self.reset_effective_settings();
        self.emit_instance_config();
    }

    /// Emit instance_settings_changed event to the node (if state is set).
    fn emit_instance_config(&self) {
        if let Some(ref state) = self.state {
            let _ = state.master.emit(
                "instance_settings_changed",
                serde_json::json!({
                    "i": self.internal_id,
                    "t": self.tps,
                    "th": self.threshold,
                }),
            );
        }
    }

    /// Reset effective TPS/threshold so load balancing recalculates from new base values.
    pub fn reset_effective_settings(&mut self) {
        self.effective_tps = None;
        self.effective_threshold = None;
    }

    // ── Password ───────────────────────────────────────────────────────────

    pub fn set_password(&mut self, raw: Option<String>) {
        match raw {
            None => {
                self.password_hash = None;
                self.flags.remove(InstanceFlags::USE_PASSWORD);
            }
            Some(p) => {
                let hash = crate::utils::hashing::hash_password(&p).expect("argon2 hash failed");
                self.password_hash = Some(hash);
                self.flags.insert(InstanceFlags::USE_PASSWORD);
            }
        }
    }

    pub fn verify_password(&self, raw: &str) -> bool {
        match &self.password_hash {
            None => true,
            Some(hash) => verify_password(raw, hash),
        }
    }

    pub fn has_password(&self) -> bool {
        self.flags.contains(InstanceFlags::USE_PASSWORD)
    }

    // ── Players ────────────────────────────────────────────────────────────

    pub fn add_player(&mut self, player: Player) {
        self.get_or_create_view_group(player.id);
        self.players.push(player);
    }

    pub fn remove_player(&mut self, player_id: u32) -> Option<Player> {
        if let Some(pos) = self.players.iter().position(|p| p.id == player_id) {
            let was_master = self.players[pos].is_master();
            let player = self.players.remove(pos);
            self.cleanup_user(player_id);

            // The master left: the oldest remaining ready player takes the authority. Without this the
            // room has no master until somebody else enters, so a client reconnecting alone never gets
            // it back.
            if was_master {
                if let Some(next) = self.players.iter_mut().find(|p| p.is_ready()) {
                    next.flags |= PlayerFlags::INSTANCE_MASTER;
                }
            }

            Some(player)
        } else {
            None
        }
    }

    pub fn get_players(&self) -> &[Player] {
        &self.players
    }

    pub fn get_players_mut(&mut self) -> &mut Vec<Player> {
        &mut self.players
    }

    pub fn get_player(&self, player_id: u32) -> Option<&Player> {
        self.players.iter().find(|p| p.id == player_id)
    }

    /// Resolve the player owned by a client connection.
    pub fn get_player_by_client(&self, client_id: u16) -> Option<&Player> {
        self.players.iter().find(|p| p.client_id == client_id)
    }

    pub fn get_player_mut(&mut self, player_id: u32) -> Option<&mut Player> {
        self.players.iter_mut().find(|p| p.id == player_id)
    }

    /// Resolve an entity id against the players first, then the networked entities.
    ///
    /// A player is an entity, so both share the same id space and the same resolver.
    pub fn get_entity(&self, id: u32) -> Option<EntityRef<'_>> {
        if let Some(player) = self.get_player(id) {
            return Some(EntityRef::Player(player));
        }
        self.entities.get(id).map(EntityRef::Networked)
    }

    pub fn get_master(&self) -> Option<&Player> {
        self.players.iter().find(|p| {
            p.flags
                .contains(crate::player::PlayerFlags::INSTANCE_MASTER)
        })
    }

    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    pub fn is_full(&self) -> bool {
        if self.flags.contains(InstanceFlags::ALLOW_OVERLOAD) {
            return false;
        }
        self.capacity != 0 && self.players.len() >= self.capacity as usize
    }

    /// Whether an entity id is already used by a player or by a networked entity.
    #[inline]
    pub fn entity_id_used(&self, id: u32) -> bool {
        self.players.iter().any(|p| p.id == id) || self.entities.contains(id)
    }

    /// Find the lowest entity id not currently in use (starting from 0).
    ///
    /// Players and networked entities share the same id space: a player is an entity, and the ids
    /// are always allocated by the relay (never derived from the world), so one space is enough.
    pub fn next_entity_id(&self) -> u32 {
        for id in 0..u32::MAX {
            if !self.entity_id_used(id) {
                return id;
            }
        }
        u32::MAX
    }

    // ── Ownership requests ────────────────────────────────────────────────

    /// Register an ownership request and return its id, or `None` when no id is free.
    ///
    /// `timeout` is how long a privileged player has to answer it: it follows the client timeout of
    /// the relay, a client has no reason to wait longer than that for a room.
    pub fn push_ownership_request(
        &mut self,
        entity: u32,
        requester: u32,
        receiver: u32,
        timeout: Duration,
    ) -> Option<u16> {
        for _ in 0..u16::MAX {
            let rid = self.next_ownership_request;
            self.next_ownership_request = rid.wrapping_add(1);

            if rid == 0 || self.pending_ownership.contains_key(&rid) {
                continue;
            }

            self.pending_ownership.insert(
                rid,
                PendingOwnership {
                    entity,
                    requester,
                    receiver,
                    expires_at: Instant::now() + timeout,
                },
            );

            return Some(rid);
        }

        None
    }

    /// Drop and return every ownership request that nobody answered in time.
    pub fn expired_ownership_requests(&mut self) -> Vec<(u16, PendingOwnership)> {
        let now = Instant::now();

        let expired: Vec<u16> = self
            .pending_ownership
            .iter()
            .filter(|(_, pending)| pending.expires_at <= now)
            .map(|(rid, _)| *rid)
            .collect();

        expired
            .into_iter()
            .filter_map(|rid| {
                self.pending_ownership
                    .remove(&rid)
                    .map(|pending| (rid, pending))
            })
            .collect()
    }

    // ── ViewGroup ──────────────────────────────────────────────────────────

    /// Get or create the automatic view group for a player.
    pub fn get_or_create_view_group(&mut self, player_id: u32) -> &mut ViewGroup {
        let group_id = player_id;
        if !self.view_groups.iter().any(|g| g.id == group_id) {
            let mut g = ViewGroup::new(group_id, Some(format!("User_{player_id}")));
            g.add_member(player_id);
            g.add_visible_group(group_id);
            self.view_groups.push(g);
        }
        self.view_groups
            .iter_mut()
            .find(|g| g.id == group_id)
            .unwrap()
    }

    pub fn create_custom_group(&mut self, name: Option<String>) -> &mut ViewGroup {
        let id = self.next_view_group_id;
        self.next_view_group_id += 1;
        self.view_groups.push(ViewGroup::new(id, name));
        self.view_groups.last_mut().unwrap()
    }

    pub fn get_view_group(&self, group_id: u32) -> Option<&ViewGroup> {
        self.view_groups.iter().find(|g| g.id == group_id)
    }

    pub fn get_view_group_mut(&mut self, group_id: u32) -> Option<&mut ViewGroup> {
        self.view_groups.iter_mut().find(|g| g.id == group_id)
    }

    pub fn remove_view_group(&mut self, group_id: u32) -> bool {
        // Cannot remove auto-groups.
        if group_id <= u32::from(u16::MAX) {
            return false;
        }
        if let Some(pos) = self.view_groups.iter().position(|g| g.id == group_id) {
            self.view_groups.remove(pos);
            for g in &mut self.view_groups {
                g.remove_visible_group(group_id);
            }
            true
        } else {
            false
        }
    }

    pub fn get_user_groups(&self, player_id: u32) -> Vec<u32> {
        self.view_groups
            .iter()
            .filter(|g| g.is_member(player_id))
            .map(|g| g.id)
            .collect()
    }

    /// Check whether `viewer_id` can see `target_id` via shared ViewGroup visibility.
    pub fn can_user_see_user(&self, viewer_id: u32, target_id: u32) -> bool {
        if viewer_id == target_id {
            return true;
        }
        let viewer_groups = self.get_user_groups(viewer_id);
        let target_groups = self.get_user_groups(target_id);
        for vg_id in &viewer_groups {
            if let Some(vg) = self.get_view_group(*vg_id) {
                for tg_id in &target_groups {
                    if vg.can_see_group(*tg_id) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Remove all ViewGroup memberships for a player; delete empty auto-groups.
    pub fn cleanup_user(&mut self, player_id: u32) {
        for g in &mut self.view_groups {
            g.remove_member(player_id);
        }
        let auto_id = player_id;
        if let Some(pos) = self
            .view_groups
            .iter()
            .position(|g| g.id == auto_id && g.members.is_empty())
        {
            self.view_groups.remove(pos);
        }

        // Remove hearing map entries involving this player (as listener or speaker).
        self.hearing_map
            .retain(|&(listener, speaker, _), _| listener != player_id && speaker != player_id);
    }

    // ── Moderation ────────────────────────────────────────────────────────

    pub fn get_moderated(&self, user_id: u32, address: &str) -> Option<&UserModerated> {
        self.moderated
            .iter()
            .find(|m| m.user_id == user_id && m.address == address)
    }

    pub fn get_moderated_by_user(&self, user_id: u32, address: &str) -> Option<&UserModerated> {
        self.get_moderated(user_id, address)
    }

    // ── Load Balancing ────────────────────────────────────────────────────

    /// Calculate adaptive TPS and threshold based on load.
    /// Updates internal effective_tps/threshold and returns whether values changed.
    /// Returns (effective_tps, effective_threshold, changed).
    ///
    /// The TPS curve is **primarily driven by real tick performance (ms/tick)**.
    /// Player count acts as a secondary modulator — it can only tighten the perf-based
    /// reduction further, never relax it.
    pub fn update_adaptive_settings(
        &mut self,
        config: &crate::config::LoadBalancingConfig,
    ) -> (u8, f32, bool) {
        let enabled = self.load_balancing_enabled.unwrap_or(config.enabled);

        if !enabled {
            let changed = self.effective_tps != Some(self.tps)
                || self.effective_threshold != Some(self.threshold);
            self.effective_tps = Some(self.tps);
            self.effective_threshold = Some(self.threshold);
            return (self.tps, self.threshold, changed);
        }

        // ── Perf factor (primary driver) ──────────────────────────────────
        // Derives the TPS multiplier directly from how long the last tick took
        // relative to the tick budget.
        let tick_budget = 1000.0 / self.tps as f32;
        let perf_factor = compute_perf_factor(self.last_tick_duration, tick_budget, config);

        // ── Player factor (secondary modulator) ────────────────────────────
        // Only used when the perf factor is healthy (>0.85), and even then it
        // can only *reduce* the TPS, never raise it above what perf allows.
        let player_count = self.players.len();
        let player_factor = config
            .tiers
            .iter()
            .find(|tier| player_count <= tier.max_players)
            .map(|tier| tier.tps_factor)
            .unwrap_or(0.50);

        // Combine: perf is king; player factor only nudges down when perf is good.
        let combined = if perf_factor >= 0.90 {
            // Perf is healthy — allow player count to influence, but weighted
            // heavily toward perf (perf_weight ≈ 0.8–0.9 in config).
            perf_factor * config.perf_weight + player_factor * config.player_weight
        } else {
            // Perf is the bottleneck — use the more restrictive of the two.
            perf_factor.min(player_factor)
        };

        // Calculate effective values
        let new_tps = ((self.tps as f32 * combined).max(config.min_tps as f32) as u8).min(self.tps);

        // Make threshold more aggressive under high load
        let threshold_multiplier = if combined < 0.7 {
            1.0 + (1.0 - combined) * 0.8
        } else {
            1.0 + (1.0 - combined) * 0.5
        };
        let new_threshold = self.threshold * threshold_multiplier;

        // Check if values changed
        let changed = self.effective_tps != Some(new_tps)
            || (self.effective_threshold.is_some()
                && (self.effective_threshold.unwrap() - new_threshold).abs() > 0.001);

        self.effective_tps = Some(new_tps);
        self.effective_threshold = Some(new_threshold);

        (new_tps, new_threshold, changed)
    }

    /// Get current effective TPS (taking load balancing into account).
    ///
    /// Perf-first: the TPS is driven primarily by real tick duration;
    /// player count is a secondary modulator.
    pub fn get_effective_tps(&self, config: &crate::config::LoadBalancingConfig) -> u8 {
        if let Some(tps) = self.effective_tps {
            return tps;
        }
        // Not yet calculated — compute ad-hoc (but do not store).
        let enabled = self.load_balancing_enabled.unwrap_or(config.enabled);
        if !enabled {
            return self.tps;
        }

        let tick_budget = 1000.0 / self.tps as f32;
        let perf_factor = compute_perf_factor(self.last_tick_duration, tick_budget, config);

        let player_count = self.players.len();
        let player_factor = config
            .tiers
            .iter()
            .find(|tier| player_count <= tier.max_players)
            .map(|tier| tier.tps_factor)
            .unwrap_or(0.50);

        let combined = if perf_factor >= 0.90 {
            perf_factor * config.perf_weight + player_factor * config.player_weight
        } else {
            perf_factor.min(player_factor)
        };

        ((self.tps as f32 * combined).max(config.min_tps as f32) as u8).min(self.tps)
    }

    /// Get current effective threshold (taking load balancing into account).
    pub fn get_effective_threshold(&self, _config: &crate::config::LoadBalancingConfig) -> f32 {
        if let Some(threshold) = self.effective_threshold {
            threshold
        } else {
            // Not yet calculated
            self.threshold
        }
    }

    /// Get both effective TPS and threshold at once.
    pub fn get_effective_settings(&self, config: &crate::config::LoadBalancingConfig) -> (u8, f32) {
        (
            self.get_effective_tps(config),
            self.get_effective_threshold(config),
        )
    }

    /// Get the effective TPS for a specific player.
    /// Returns custom TPS if set, otherwise adaptive TPS.
    pub fn get_player_tps(
        &self,
        player_id: u32,
        config: &crate::config::LoadBalancingConfig,
    ) -> u8 {
        if let Some(player) = self.get_player(player_id) {
            if player.custom_tps != 0 {
                return player.custom_tps;
            }
        }
        self.get_effective_tps(config)
    }

    /// Get the effective threshold for a specific player.
    /// Returns custom threshold if set, otherwise adaptive threshold.
    pub fn get_player_threshold(
        &self,
        player_id: u32,
        config: &crate::config::LoadBalancingConfig,
    ) -> f32 {
        if let Some(player) = self.get_player(player_id) {
            if player.custom_threshold != 0.0 {
                return player.custom_threshold;
            }
        }
        self.get_effective_threshold(config)
    }
}

/// Thread-safe wrapper.
pub type ArcInstance = Arc<RwLock<Instance>>;
