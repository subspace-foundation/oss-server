//! Premade groups: invites, members, and searching as one.
//!
//! A group's leader invites; a player accepts or declines. A group searches
//! as one entry and is put on one team. When its members change, its
//! searches stop.

use std::collections::{BTreeMap, HashMap};

use super::queue::{self, say, st, tell};
use super::{Outcome, Status};
use crate::player::PlayerId;
use crate::time::{TICKS_PER_SECOND, Ticks};
use crate::zone::Zone;

/// What a `?group` command or a `GROUP` message asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupOp {
    /// Invite a player, starting a group if the sender has none.
    Invite,
    /// Join the group of the player who invited.
    Accept,
    /// Turn an invite down.
    Decline,
    /// Leave the group.
    Leave,
    /// End the group (its leader only).
    Disband,
}

#[derive(Default)]
pub(crate) struct Groups {
    /// Each group's members, its leader first.
    groups: BTreeMap<u32, Vec<PlayerId>>,
    next: u32,
    /// Invites waiting for each player: (inviter, when it lapses), oldest first.
    invites: HashMap<PlayerId, Vec<(PlayerId, Ticks)>>,
}

impl Groups {
    fn of(&self, p: PlayerId) -> Option<(u32, &Vec<PlayerId>)> {
        self.groups
            .iter()
            .find(|(_, m)| m.contains(&p))
            .map(|(id, m)| (*id, m))
    }
}

/// The player's group, its leader first, if they are in one.
pub fn of(zone: &mut Zone, player: PlayerId) -> Option<Vec<PlayerId>> {
    st(zone).groups.of(player).map(|(_, m)| m.clone())
}

/// A player's group as they see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupView {
    /// Members' names, the leader first; empty when in no group.
    pub members: Vec<String>,
    /// Who the latest invite waiting for them is from.
    pub invite_from: Option<String>,
    /// Ticks until that invite lapses.
    pub invite_ticks: Option<u64>,
}

/// `player`'s group and the latest invite waiting for them.
pub fn view(zone: &mut Zone, player: PlayerId) -> GroupView {
    let now = zone.now();
    let (members, invite) = {
        let g = &st(zone).groups;
        (
            g.of(player).map(|(_, m)| m.clone()).unwrap_or_default(),
            g.invites.get(&player).and_then(|v| v.last().copied()),
        )
    };
    let name = |z: &Zone, p: PlayerId| z.players.get(p).map(|x| x.name.clone()).unwrap_or_default();
    GroupView {
        members: members.iter().map(|&p| name(zone, p)).collect(),
        invite_from: invite.map(|(p, _)| name(zone, p)),
        invite_ticks: invite.map(|(_, at)| at.0.saturating_sub(now.0)),
    }
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map(|x| x.name.clone())
        .unwrap_or_default()
}

/// Runs a group request for `player`; `name` is the other player for
/// invite, accept and decline.
pub fn op(zone: &mut Zone, player: PlayerId, op: GroupOp, name: &str) -> Outcome {
    match op {
        GroupOp::Invite => invite(zone, player, name),
        GroupOp::Accept => accept(zone, player, name),
        GroupOp::Decline => decline(zone, player, name),
        GroupOp::Leave => leave(zone, player),
        GroupOp::Disband => disband(zone, player),
    }
}

fn lookup(zone: &Zone, name: &str) -> Option<PlayerId> {
    zone.players.find_by_name(name.trim()).map(|p| p.id)
}

fn invite(zone: &mut Zone, player: PlayerId, name: &str) -> Outcome {
    let Some(target) = lookup(zone, name) else {
        return Outcome::new(Status::NotFound, format!("No player named {name}."));
    };
    if target == player {
        return Outcome::new(Status::NotAllowed, "You can't invite yourself.");
    }
    let max = st(zone).settings.max_group;
    let ticks = st(zone).settings.invite;
    let now = zone.now();
    {
        let g = &st(zone).groups;
        if let Some((_, m)) = g.of(player) {
            if m[0] != player {
                return Outcome::new(Status::NotAllowed, "Only your group's leader invites.");
            }
            if m.len() >= max {
                return Outcome::new(Status::NotAllowed, format!("Your group is full ({max})."));
            }
        }
        if g.of(target).is_some() {
            let n = name_of(zone, target);
            return Outcome::new(Status::Already, format!("{n} is already in a group."));
        }
        if g.invites
            .get(&target)
            .is_some_and(|v| v.iter().any(|(p, _)| *p == player))
        {
            let n = name_of(zone, target);
            return Outcome::new(Status::Already, format!("You've already invited {n}."));
        }
    }
    st(zone)
        .groups
        .invites
        .entry(target)
        .or_default()
        .push((player, queue::after(now, ticks)));
    let me = name_of(zone, player);
    let them = name_of(zone, target);
    // A pack shows only the latest invite, so while another is waiting the
    // invites go to chat too: the earlier one (once) and this one.
    let waiting: Vec<PlayerId> = st(zone)
        .groups
        .invites
        .get(&target)
        .map(|v| {
            v.iter()
                .filter(|(p, until)| *p != player && until.0 > now.0)
                .map(|(p, _)| *p)
                .collect()
        })
        .unwrap_or_default();
    let line = |n: &str| {
        format!("{n} invites you to their group. Type ?group accept {n} or ?group decline {n}.")
    };
    if waiting.is_empty() {
        tell(zone, target, &line(&me));
    } else {
        if let [earlier] = waiting[..] {
            let n = name_of(zone, earlier);
            say(zone, target, &line(&n));
        }
        say(zone, target, &line(&me));
    }
    super::emit(zone, |e, z| e.group_changed(z, &[target]));
    Outcome::new(
        Status::Ok,
        format!(
            "Invited {them}; the invite lasts {} s.",
            ticks / TICKS_PER_SECOND
        ),
    )
}

fn take_invite(zone: &mut Zone, player: PlayerId, from: PlayerId) -> bool {
    let g = &mut st(zone).groups;
    let Some(v) = g.invites.get_mut(&player) else {
        return false;
    };
    let before = v.len();
    v.retain(|(p, _)| *p != from);
    let took = v.len() != before;
    if v.is_empty() {
        g.invites.remove(&player);
    }
    took
}

fn accept(zone: &mut Zone, player: PlayerId, name: &str) -> Outcome {
    let Some(from) = lookup(zone, name) else {
        return Outcome::new(Status::NotFound, format!("No invite from {name}."));
    };
    if st(zone).groups.of(player).is_some() {
        return Outcome::new(Status::Already, "Leave your group first (?group leave).");
    }
    if !take_invite(zone, player, from) {
        return Outcome::new(Status::NotFound, format!("No invite from {name}."));
    }
    let max = st(zone).settings.max_group;
    let members = {
        let g = &mut st(zone).groups;
        let id = match g.of(from) {
            Some((id, m)) if m[0] == from => id,
            Some(_) => {
                return Outcome::new(Status::NotAllowed, "That invite is no longer valid.");
            }
            None => {
                let id = g.next;
                g.next = g.next.wrapping_add(1);
                g.groups.insert(id, vec![from]);
                id
            }
        };
        let Some(m) = g.groups.get_mut(&id) else {
            return Outcome::new(Status::Refused, "That group is gone.");
        };
        if m.len() >= max {
            return Outcome::new(Status::NotAllowed, "That group is full.");
        }
        m.push(player);
        m.clone()
    };
    changed(zone, &members, &members);
    let me = name_of(zone, player);
    for &m in members.iter().filter(|&&m| m != player) {
        tell(zone, m, &format!("{me} joined your group."));
    }
    let leader = name_of(zone, from);
    Outcome::new(Status::Ok, format!("You joined {leader}'s group."))
}

fn decline(zone: &mut Zone, player: PlayerId, name: &str) -> Outcome {
    let Some(from) = lookup(zone, name) else {
        return Outcome::new(Status::NotFound, format!("No invite from {name}."));
    };
    if !take_invite(zone, player, from) {
        return Outcome::new(Status::NotFound, format!("No invite from {name}."));
    }
    let me = name_of(zone, player);
    tell(zone, from, &format!("{me} declined your invite."));
    super::emit(zone, |e, z| e.group_changed(z, &[player]));
    Outcome::new(Status::Ok, "Invite declined.")
}

/// Takes `player` out of their group. Returns the group's members before.
fn remove(zone: &mut Zone, player: PlayerId) -> Option<Vec<PlayerId>> {
    let g = &mut st(zone).groups;
    let (id, before) = g.of(player).map(|(id, m)| (id, m.clone()))?;
    let mut after = before.clone();
    after.retain(|&p| p != player);
    if after.len() <= 1 {
        g.groups.remove(&id);
    } else {
        g.groups.insert(id, after);
    }
    Some(before)
}

fn leave(zone: &mut Zone, player: PlayerId) -> Outcome {
    let Some(before) = remove(zone, player) else {
        return Outcome::new(Status::Refused, "You aren't in a group.");
    };
    changed(zone, &before, &before);
    let me = name_of(zone, player);
    for &m in before.iter().filter(|&&m| m != player) {
        tell(zone, m, &format!("{me} left your group."));
    }
    Outcome::new(Status::Ok, "You left your group.")
}

fn disband(zone: &mut Zone, player: PlayerId) -> Outcome {
    let members = {
        let g = &mut st(zone).groups;
        match g.of(player) {
            Some((id, m)) if m[0] == player => {
                let m = m.clone();
                g.groups.remove(&id);
                m
            }
            Some(_) => return Outcome::new(Status::NotAllowed, "Only the leader disbands."),
            None => return Outcome::new(Status::Refused, "You aren't in a group."),
        }
    };
    changed(zone, &members, &members);
    for &m in members.iter().filter(|&&m| m != player) {
        tell(zone, m, "Your group was disbanded.");
    }
    Outcome::new(Status::Ok, "Group disbanded.")
}

/// After a membership change: the old group's searches stop, and its
/// members are told.
fn changed(zone: &mut Zone, old: &[PlayerId], tell_them: &[PlayerId]) {
    if queue::drop_entries(zone, old) {
        for &p in tell_them {
            tell(zone, p, "Your group changed, so its search stopped.");
        }
        super::emit(zone, |e, z| e.queues_changed(z));
    }
    super::emit(zone, |e, z| e.group_changed(z, tell_them));
}

/// A player left the zone: out of their group and every invite.
pub(crate) fn forget(zone: &mut Zone, player: PlayerId) {
    if let Some(before) = remove(zone, player) {
        let rest: Vec<PlayerId> = before.iter().copied().filter(|&p| p != player).collect();
        changed(zone, &before, &rest);
        let me = name_of(zone, player);
        for &m in &rest {
            tell(zone, m, &format!("{me} left your group."));
        }
    }
    let mut touched = Vec::new();
    {
        let g = &mut st(zone).groups;
        g.invites.remove(&player);
        for (to, v) in g.invites.iter_mut() {
            let before = v.len();
            v.retain(|(p, _)| *p != player);
            if v.len() != before {
                touched.push(*to);
            }
        }
        g.invites.retain(|_, v| !v.is_empty());
    }
    if !touched.is_empty() {
        super::emit(zone, |e, z| e.group_changed(z, &touched));
    }
}

/// Lapses old invites.
pub(crate) fn expire(zone: &mut Zone) {
    let now = zone.now();
    let mut lapsed = Vec::new();
    {
        let g = &mut st(zone).groups;
        for (to, v) in g.invites.iter_mut() {
            let before = v.len();
            v.retain(|(_, at)| *at > now);
            if v.len() != before {
                lapsed.push(*to);
            }
        }
        g.invites.retain(|_, v| !v.is_empty());
    }
    if !lapsed.is_empty() {
        super::emit(zone, |e, z| e.group_changed(z, &lapsed));
    }
}
