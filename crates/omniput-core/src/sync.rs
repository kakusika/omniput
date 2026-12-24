//! Wire conversion and validation between `omniput_config::ManagedState` and
//! `omniput.net.v1.GroupStateSync`.

use std::net::SocketAddr;

use omniput_config::{
    GroupInfo, GroupMemberState, ManagedState, MemberDisplay, MemberDisplays, MemberPosition,
    STATE_VERSION, SyncStamp, validate_managed_state,
};
use omniput_net::{Fingerprint, fingerprint_from_pubkey};
use omniput_proto::net_wire::net::{
    GroupStateSync, NetGroupInfo, NetGroupMember, NetMemberDisplay, NetMemberDisplays,
    NetMemberPosition, NetSyncStamp,
};

/// Encodes a [`ManagedState`] as a [`GroupStateSync`] protobuf message.
///
/// Returns `None` if the state does not yet belong to a group.
#[must_use]
pub fn managed_state_to_proto(state: &ManagedState) -> Option<GroupStateSync> {
    let group = state.group.as_ref()?;
    let members = state
        .members
        .iter()
        .filter_map(|m| {
            let public_key = decode_hex_32(&m.public_key_hex)?;
            Some(NetGroupMember {
                fingerprint: m.fingerprint.clone(),
                name: m.name.clone(),
                public_key: public_key.to_vec(),
                introduced_by: m.introduced_by.clone().unwrap_or_default(),
                removed: m.removed,
                stamp: Some(stamp_to_proto(&m.stamp)),
                addr_hints: m.addr_hints.clone(),
                addrs_stamp: Some(stamp_to_proto(&m.addrs_stamp)),
                position: m.position.as_ref().map(|p| NetMemberPosition {
                    x: p.x,
                    y: p.y,
                    stamp: Some(stamp_to_proto(&p.stamp)),
                }),
                displays: m.displays.as_ref().map(|d| NetMemberDisplays {
                    list: d
                        .list
                        .iter()
                        .map(|d| NetMemberDisplay {
                            name: d.name.clone(),
                            x: d.x,
                            y: d.y,
                            width: d.width,
                            height: d.height,
                        })
                        .collect(),
                    stamp: Some(stamp_to_proto(&d.stamp)),
                }),
            })
        })
        .collect();

    Some(GroupStateSync {
        sync_seq: 0,
        group: Some(NetGroupInfo {
            id: group.id.clone(),
            name: group.name.clone(),
        }),
        lamport: state.lamport,
        members,
    })
}

/// Validates and decodes an incoming [`GroupStateSync`] into [`ManagedState`].
pub fn proto_to_managed_state(sync: &GroupStateSync) -> Result<ManagedState, String> {
    let net_group = sync
        .group
        .as_ref()
        .ok_or_else(|| "missing group metadata in sync packet".to_string())?;
    let group_id = net_group.id.trim();
    if group_id.is_empty() {
        return Err("empty group id in sync packet".to_string());
    }
    let group = GroupInfo {
        id: group_id.to_string(),
        name: if net_group.name.trim().is_empty() {
            "default".to_string()
        } else {
            net_group.name.clone()
        },
    };

    let mut members = Vec::with_capacity(sync.members.len());
    for m in &sync.members {
        let fp = Fingerprint::from_hex(&m.fingerprint)
            .map_err(|_| format!("invalid member fingerprint `{}`", m.fingerprint))?;
        let pk: [u8; 32] = m
            .public_key
            .as_slice()
            .try_into()
            .map_err(|_| format!("invalid public key length for `{}`", m.name))?;
        if fingerprint_from_pubkey(&pk) != fp {
            return Err(format!(
                "member `{}` fingerprint does not match public key",
                m.name
            ));
        }
        let introduced_by = if m.introduced_by.trim().is_empty() {
            None
        } else {
            let intro_fp = Fingerprint::from_hex(&m.introduced_by)
                .map_err(|_| format!("invalid introduced_by fingerprint for `{}`", m.name))?;
            Some(intro_fp.to_hex())
        };
        let stamp = proto_to_stamp(
            m.stamp
                .as_ref()
                .ok_or_else(|| format!("missing member stamp for `{}`", m.name))?,
        )?;
        let addrs_stamp = proto_to_stamp(
            m.addrs_stamp
                .as_ref()
                .ok_or_else(|| format!("missing member addrs_stamp for `{}`", m.name))?,
        )?;
        let mut addr_hints = Vec::with_capacity(m.addr_hints.len());
        for raw_addr in &m.addr_hints {
            let parsed: SocketAddr = raw_addr
                .trim()
                .parse()
                .map_err(|err| format!("invalid addr hint `{raw_addr}` for `{}`: {err}", m.name))?;
            if !parsed.ip().is_unspecified() {
                let s = parsed.to_string();
                if !addr_hints.contains(&s) {
                    addr_hints.push(s);
                }
            }
        }
        addr_hints.sort();

        let layout_stamp = |stamp: &Option<NetSyncStamp>| {
            proto_to_stamp(
                stamp
                    .as_ref()
                    .ok_or_else(|| format!("missing layout stamp for `{}`", m.name))?,
            )
        };
        let position = match &m.position {
            Some(p) => Some(MemberPosition {
                x: p.x,
                y: p.y,
                stamp: layout_stamp(&p.stamp)?,
            }),
            None => None,
        };
        let displays = match &m.displays {
            Some(d) => Some(MemberDisplays {
                list: d
                    .list
                    .iter()
                    .map(|d| MemberDisplay {
                        name: d.name.clone(),
                        x: d.x,
                        y: d.y,
                        width: d.width,
                        height: d.height,
                    })
                    .collect(),
                stamp: layout_stamp(&d.stamp)?,
            }),
            None => None,
        };

        members.push(GroupMemberState {
            fingerprint: fp.to_hex(),
            name: m.name.clone(),
            public_key_hex: encode_hex_32(&pk),
            introduced_by,
            removed: m.removed,
            stamp,
            addr_hints,
            addrs_stamp,
            position,
            displays,
        });
    }
    members.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));

    let state = ManagedState {
        version: STATE_VERSION,
        group: Some(group),
        lamport: sync.lamport,
        members,
    };
    validate_managed_state(None, &state).map_err(|err| err.to_string())?;
    Ok(state)
}

/// Returns `true` when two [`ManagedState`] values have identical group,
/// membership, and layout CRDT state (ignoring local-only Lamport advance).
#[must_use]
pub fn states_equivalent(a: &ManagedState, b: &ManagedState) -> bool {
    a.group == b.group && a.members == b.members
}

#[must_use]
pub fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[must_use]
pub fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn stamp_to_proto(stamp: &SyncStamp) -> NetSyncStamp {
    NetSyncStamp {
        seq: stamp.seq,
        actor: stamp.actor.clone(),
    }
}

fn proto_to_stamp(stamp: &NetSyncStamp) -> Result<SyncStamp, String> {
    let fp = Fingerprint::from_hex(&stamp.actor)
        .map_err(|_| format!("invalid stamp actor fingerprint `{}`", stamp.actor))?;
    Ok(SyncStamp {
        seq: stamp.seq,
        actor: fp.to_hex(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_sync_round_trips_and_rejects_mismatched_key_or_bad_addr() {
        let pk = [0x42u8; 32];
        let fp = fingerprint_from_pubkey(&pk);
        let fp_hex = fp.to_hex();

        let mut state = ManagedState::default();
        state.set_group(Some(GroupInfo {
            id: "grp-1".to_string(),
            name: "default".to_string(),
        }));
        state.upsert_member(
            fp_hex.clone(),
            "laptop".to_string(),
            encode_hex_32(&pk),
            None,
            vec!["127.0.0.1:24950".to_string()],
            &fp_hex,
        );
        state.set_displays(
            &fp_hex,
            vec![MemberDisplay {
                name: "DP-1".to_string(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            }],
            &fp_hex,
        );
        state.set_position(&fp_hex, (-300, 40), &fp_hex).unwrap();

        let mut wire = managed_state_to_proto(&state).unwrap();
        let decoded = proto_to_managed_state(&wire).unwrap();
        assert!(states_equivalent(&state, &decoded));

        // Mismatched fingerprint/public key must be rejected.
        wire.members[0].public_key = vec![0x99u8; 32];
        assert!(proto_to_managed_state(&wire).is_err());

        // Restore key, inject invalid socket addr hint -> rejected.
        wire.members[0].public_key = pk.to_vec();
        wire.members[0]
            .addr_hints
            .push("not-a-socket-addr".to_string());
        assert!(proto_to_managed_state(&wire).is_err());
    }
}
