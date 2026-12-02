//! The anticheat's `ground` check on a claim that carries no new position (a status-only move): it
//! is not judged while the server has the player at rest, and judged like any other claim while the
//! server has the player falling, since accepting it would end the fall.
use super::pending_move_tests::{InboxItem, standing, turned, walking};
use super::*;
use horizon_core::geometry::{Axis, VoxelShape};
use horizon_core::nbt::Tag;
use horizon_world::{
    block_collision::BlockCollisionRegistry,
    collision::CachedCollisionRegistry,
    registry::{BlockRegistry, BlockStateId},
};
use std::sync::Arc;

fn shape_tag(shape: &VoxelShape) -> Tag {
    let sizes = shape.sizes();
    let mut bits = Vec::new();
    for z in 0..sizes[2] {
        for y in 0..sizes[1] {
            for x in 0..sizes[0] {
                bits.push(u8::from(shape.is_full(x as i32, y as i32, z as i32)));
            }
        }
    }
    let (min, max) = shape.discrete_bounds();
    let mut fields = vec![
        ("occupied", Tag::ByteArray(bits)),
        ("cube", Tag::Byte(i8::from(shape.is_cube()))),
        (
            "cube_axes",
            Tag::Byte(
                shape
                    .cube_coordinate_axes()
                    .iter()
                    .enumerate()
                    .fold(0, |mask, (i, on)| mask | (i8::from(*on) << i)),
            ),
        ),
        ("discrete_min", Tag::IntArray(min.to_vec())),
        ("discrete_max", Tag::IntArray(max.to_vec())),
    ];
    for (axis, name) in [(Axis::X, "x"), (Axis::Y, "y"), (Axis::Z, "z")] {
        fields.push((
            name,
            Tag::LongArray(
                shape
                    .coordinates(axis)
                    .iter()
                    .map(|v| v.to_bits() as i64)
                    .collect(),
            ),
        ));
    }
    Tag::compound(fields)
}

/// A block registry of air alone, and its (empty) collision table.
fn air_only() -> (BlockRegistry, Tag) {
    let states = vec![Tag::compound([("id", Tag::String("minecraft:air".into()))])];
    let registry = BlockRegistry::from_nbt(&Tag::compound([
        ("DataVersion", Tag::Int(horizon_world::DATA_VERSION)),
        ("states", Tag::List(states.clone())),
        ("defaults", Tag::compound([("minecraft:air", Tag::Int(0))])),
    ]))
    .unwrap();
    let table = Tag::compound([
        ("DataVersion", Tag::Int(horizon_world::DATA_VERSION)),
        ("states", Tag::List(states)),
        ("shapes", Tag::List(vec![shape_tag(&VoxelShape::empty())])),
        ("cached_shapes", Tag::IntArray(vec![0])),
    ]);
    (registry, table)
}

/// A status-only move that claims the ground.
fn on_the_ground() -> S {
    S::MovePlayerStatus(play::MovePlayerStatus { flags: 1 })
}

/// Guest 0 of `hub` sends `claims` after the packets already in its inbox, in a world of air around
/// `(0, 64, 0)`: the `ground` level it ends with.
fn claim_the_ground(hub: &mut Hub, claims: Vec<S>) -> f32 {
    claim_the_ground_in(hub, claims, &AROUND)
}

/// The chunks around `(0, 64, 0)`.
const AROUND: [(i32, i32); 4] = [(-1, -1), (-1, 0), (0, -1), (0, 0)];

/// `claim_the_ground` with only the chunks `held` in the server's world.
fn claim_the_ground_in(hub: &mut Hub, claims: Vec<S>, held: &[(i32, i32)]) -> f32 {
    let (registry, table) = air_only();
    let cached = CachedCollisionRegistry::from_nbt(&table, &registry).unwrap();
    let collision = BlockCollisionRegistry::new(Arc::new(cached)).unwrap();
    let mut world = World::new(BlockStateId(0), 0);
    for &(x, z) in held {
        world
            .chunks
            .insert((x, z), Arc::new(crate::chunk::Chunk::empty(x, z)));
    }
    hub.guests.update(0, |g| {
        g.inbox
            .extend(claims.into_iter().map(InboxItem::uncredited))
    });
    let (mut next_entity, border) = (2, crate::worldborder::WorldBorder::default());
    let mut ctx = TickCtx {
        sea_level: 63,
        world: &mut world,
        entities: &[],
        next_entity: &mut next_entity,
        spawn: [0.5, 64.0, 0.5],
        spawn_angle: [0.0; 2],
        spawn_dimension: "minecraft:overworld",
        difficulty: 2,
        difficulty_locked: false,
        clock_rate: 1.0,
        tick_rate: 20.0,
        tick_frozen: false,
        tick_steps: Default::default(),
        collision: Some(&collision),
        border: &border,
        streaming: None,
    };
    let _ = hub.drain_packets(&mut ctx);
    let config = &hub.anticheat.as_deref().unwrap().config;
    hub.guests[0]
        .anticheat
        .vl(config, horizon_anticheat::Check::Ground, hub.ticks)
}

/// The anticheat's defaults, writing no log and no strikes file.
fn quiet() -> horizon_anticheat::Config {
    horizon_anticheat::Config {
        log: String::new(),
        strikes: String::new(),
        ..horizon_anticheat::Config::default()
    }
}

#[test]
fn a_ground_claim_without_a_position_is_judged_while_the_server_has_the_player_falling() {
    // In mid-air, half a block into a fall: the claim is flagged and dropped, the fall goes on.
    let fell = S::MovePlayerPos(play::MovePlayerPos {
        x: 0.0,
        y: 63.5,
        z: 0.0,
        flags: 0,
    });
    let mut hub = standing(false, vec![fell]);
    hub.set_anticheat(quiet());
    // The same claim again at the same spot, with a turn of the head or without: dropped, but
    // flagged only once.
    let claims = vec![on_the_ground(), turned(30.0), on_the_ground(), turned(60.0)];
    assert_eq!(claim_the_ground(&mut hub, claims), 1.0, "flagged once");
    let g = &hub.guests[0];
    assert_eq!(g.position, [0.0, 63.5, 0.0]);
    assert!(!g.on_ground, "the claims were dropped");

    // Standing still where the server has the player at rest: on the ground, or not falling (a
    // move across): not judged.
    for (on_ground, inbox) in [(true, vec![]), (false, vec![walking(0.5)])] {
        let mut hub = standing(false, inbox);
        hub.guests.update(0, |g| g.on_ground = on_ground);
        hub.set_anticheat(quiet());
        let level = claim_the_ground(&mut hub, vec![on_the_ground()]);
        assert_eq!(level, 0.0, "on the ground: {on_ground}");
        assert!(hub.guests[0].on_ground, "the claim stands");
    }
}

/// Guest 0's packets so far, decoded.
fn sent(rx: &std::sync::mpsc::Receiver<crate::lan::Out>) -> Vec<C> {
    rx.try_iter()
        .flat_map(|out| match out {
            crate::lan::Out::Packet(body) => vec![body],
            crate::lan::Out::Packets(bodies) => bodies,
            _ => Vec::new(),
        })
        .map(|body| {
            let mut reader = horizon_protocol::buf::Reader::new(&body);
            C::decode(reader.varint().unwrap(), reader.rest()).unwrap()
        })
        .collect()
}

/// The cells guest 0 was told about since the last call, in order.
fn corrected(rx: &std::sync::mpsc::Receiver<crate::lan::Out>) -> Vec<[i32; 3]> {
    sent(rx)
        .into_iter()
        .filter_map(|p| match p {
            C::BlockUpdate(u) => Some(u.pos),
            _ => None,
        })
        .collect()
}

/// `standing(false, inbox)` keeping guest 0's packets, placed with the chunks around it sent.
fn standing_heard(inbox: Vec<S>) -> (Hub, std::sync::mpsc::Receiver<crate::lan::Out>) {
    let (mut hub, rx) = hub_with_a_guest();
    hub.ticks = 10;
    hub.guests.update(0, |g| {
        g.load_timeout = 0;
        g.position = [0.0, 64.0, 0.0];
        g.first_good = g.position;
        g.yaw = 0.0;
        g.pitch = 0.0;
        g.last_reported = (g.position, [0.0, 0.0]);
        g.ticks = 1;
        g.placed = true;
        g.center = Some((0, 0));
        g.sent_chunks.extend(AROUND);
        g.inbox.extend(inbox.into_iter().map(InboxItem::uncredited));
    });
    (hub, rx)
}

/// The next tick, the hub's and the guest's: one position move each.
fn next_tick(hub: &mut Hub, ticks: u64) {
    hub.ticks += ticks;
    hub.guests.update(0, |g| {
        g.ticks += ticks;
        g.position_this_tick = false;
    });
}

fn moved_to(x: f64, y: f64, flags: u8) -> S {
    S::MovePlayerPos(play::MovePlayerPos {
        x,
        y,
        z: 0.0,
        flags,
    })
}

fn to(y: f64, flags: u8) -> S {
    moved_to(0.0, y, flags)
}

/// The cells under a player at `(0, y, 0)` and the layer below them.
fn under(y: i32) -> Vec<[i32; 3]> {
    [y, y - 1]
        .into_iter()
        .flat_map(|y| [[-1, y, -1], [0, y, -1], [-1, y, 0], [0, y, 0]])
        .collect()
}

#[test]
fn a_refused_ground_claim_is_told_the_blocks_under_the_claimed_spot() {
    // A client on a block the server doesn't have (a ghost block): its claim is dropped, and it is
    // told at once what is under the spot it claimed, not where the server had it before.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    hub.set_anticheat(quiet());
    assert_eq!(
        claim_the_ground(&mut hub, Vec::new()),
        0.0,
        "the fall itself"
    );
    let _ = sent(&rx);
    next_tick(&mut hub, 1);
    let level = claim_the_ground(&mut hub, vec![to(63.0, 1)]);
    assert_eq!(hub.guests[0].position, [0.0, 63.0, 0.0]);
    assert!(level > 0.9, "flagged: {level}");
    assert!(!hub.guests[0].on_ground, "the claim was dropped");
    assert_eq!(corrected(&rx), under(62));

    // Until the blocks arrive the client stands on what it has, walking the floor it sees, and its
    // claims go on: dropped, not flagged, for the first second; new cells told, with those ahead
    // of the move, and not again from where it stands.
    next_tick(&mut hub, 1);
    let again = claim_the_ground(&mut hub, vec![moved_to(0.5, 63.0, 1)]);
    next_tick(&mut hub, 1);
    let still = claim_the_ground(&mut hub, vec![on_the_ground(), turned(30.0)]);
    assert!(
        again <= level && still <= level,
        "not flagged again: {level} {again} {still}"
    );
    assert!(!hub.guests[0].on_ground);
    let ahead: Vec<[i32; 3]> = [62, 61]
        .into_iter()
        .flat_map(|y| (0..=2).flat_map(move |x| [[x, y, -1], [x, y, 0]]))
        .collect();
    assert_eq!(corrected(&rx), ahead);

    // After that second, still claiming: the same repair, flagged.
    next_tick(&mut hub, 20);
    let after = claim_the_ground(&mut hub, vec![moved_to(0.6, 63.0, 1)]);
    assert!(after > still, "flagged again: {still} {after}");
}

#[test]
fn a_ground_claim_lower_every_tick_has_no_grace() {
    // A no-fall: the ground claimed on every tick of a fall. Its first refused claim is told the
    // blocks under it like any, but the next, lower, is no client waiting on a block it stands
    // on: flagged.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    hub.set_anticheat(quiet());
    claim_the_ground(&mut hub, Vec::new());
    next_tick(&mut hub, 1);
    let first = claim_the_ground(&mut hub, vec![to(63.0, 1)]);
    next_tick(&mut hub, 1);
    let lower = claim_the_ground(&mut hub, vec![to(62.0, 1)]);
    assert!(lower > first, "flagged: {first} {lower}");
    assert_eq!(corrected(&rx).len(), 16, "both told");
}

#[test]
fn a_ground_claim_higher_on_cells_told_keeps_its_grace() {
    // A ghost slab, then the full block beside it: a step up on the cells already told. The step
    // is flagged, but the claims on at its height are not, within the repair's grace; a step down
    // on them moves nothing, and stays flagged.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    hub.set_anticheat(quiet());
    hub.guests.update(0, |g| {
        g.sent_chunks = [(0, 0), (0, -1)].into_iter().collect()
    });
    claim_the_ground(&mut hub, Vec::new());
    let _ = sent(&rx);
    next_tick(&mut hub, 1);
    let slab = claim_the_ground(&mut hub, vec![to(62.5, 1)]);
    assert!(slab > 0.9, "refused: {slab}");
    assert_eq!(corrected(&rx).len(), 4, "the tracked cells told");
    next_tick(&mut hub, 1);
    let step = claim_the_ground(&mut hub, vec![moved_to(-0.1, 63.0, 1)]);
    next_tick(&mut hub, 1);
    let on = claim_the_ground(&mut hub, vec![moved_to(-0.2, 63.0, 1)]);
    assert!(step > slab && on <= step, "{slab} {step} {on}");
    next_tick(&mut hub, 1);
    let down = claim_the_ground(&mut hub, vec![moved_to(-0.3, 62.5, 1)]);
    next_tick(&mut hub, 1);
    let below = claim_the_ground(&mut hub, vec![moved_to(-0.4, 62.5, 1)]);
    assert!(down > on && below > down, "{on} {down} {below}");
    assert!(corrected(&rx).is_empty(), "nothing told again");
}

#[test]
fn a_floating_ground_claim_is_told_the_blocks_under_it() {
    // With the ground check off, a claim with nothing around the body stands, and the client is
    // told what is under it.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    let mut config = quiet();
    config.ground.enabled = false;
    hub.set_anticheat(config);
    hub.guests.update(0, |g| g.loading = false);
    assert_eq!(claim_the_ground(&mut hub, Vec::new()), 0.0);
    let _ = sent(&rx);
    hub.ticks += 1;
    assert_eq!(claim_the_ground(&mut hub, vec![on_the_ground()]), 0.0);
    assert!(hub.guests[0].on_ground, "the claim stands");
    assert_eq!(corrected(&rx), under(63));
}

#[test]
fn a_moving_refused_claim_is_told_the_blocks_ahead_in_chunks_it_tracks() {
    // Walking a floor the server doesn't have, a sprinting client is on the next cell before its
    // correction arrives: the blocks a block and two ahead are told with those under it. In a
    // chunk the client doesn't track, under it or ahead: none.
    let east = [(0, 0), (0, -1)];
    for (x, tracked, told) in [
        (0.5, &east[..], vec![0, 1, 2]),
        (-0.5, &AROUND[..], vec![-3, -2, -1]),
        (-0.5, &east[..], vec![]),
    ] {
        let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
        hub.set_anticheat(quiet());
        hub.guests
            .update(0, |g| g.sent_chunks = tracked.iter().copied().collect());
        claim_the_ground(&mut hub, Vec::new());
        let _ = sent(&rx);
        next_tick(&mut hub, 1);
        let level = claim_the_ground(&mut hub, vec![moved_to(x, 63.0, 1)]);
        assert!(level > 0.9, "refused: {level}");
        let cells = corrected(&rx);
        let mut xs: Vec<i32> = cells.iter().map(|c| c[0]).collect();
        xs.sort_unstable();
        xs.dedup();
        assert_eq!(xs, told, "moving {x}: {cells:?}");
        assert!(cells.iter().all(|c| [62, 61].contains(&c[1])), "{cells:?}");
    }
}

#[test]
fn a_column_the_server_does_not_hold_is_not_told() {
    // A far column the client was sent, which the server doesn't hold, reads as air: telling it
    // could take a block from the client.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    hub.set_anticheat(quiet());
    let held = [(-1, 0), (0, 0)];
    claim_the_ground_in(&mut hub, Vec::new(), &held);
    let _ = sent(&rx);
    next_tick(&mut hub, 1);
    let level = claim_the_ground_in(&mut hub, vec![to(63.0, 1)], &held);
    assert!(level > 0.9, "refused: {level}");
    let held_cells: Vec<_> = under(62).into_iter().filter(|c| c[2] == 0).collect();
    assert_eq!(corrected(&rx), held_cells);
}

#[test]
fn an_edge_step_spends_no_repairs_grace() {
    // A claim that stood with nothing around the body (an edge step) is told the blocks under it,
    // but begins no repair: a refused claim soon after is flagged, and its own repair's grace runs
    // from there.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    let mut config = quiet();
    config.ground.enabled = false;
    hub.set_anticheat(config);
    hub.guests.update(0, |g| g.loading = false);
    claim_the_ground(&mut hub, Vec::new());
    let _ = sent(&rx);
    next_tick(&mut hub, 1);
    claim_the_ground(&mut hub, vec![on_the_ground()]);
    assert_eq!(corrected(&rx), under(63), "the edge step told");

    hub.anticheat.as_deref_mut().unwrap().config.ground.enabled = true;
    next_tick(&mut hub, 10);
    let refused = claim_the_ground(&mut hub, vec![to(63.0, 1)]);
    assert!(refused > 0.9, "flagged: {refused}");
    next_tick(&mut hub, 15);
    let later = claim_the_ground(&mut hub, vec![moved_to(0.5, 63.0, 1)]);
    assert!(later <= refused, "in its repair's grace: {refused} {later}");
}

#[test]
fn a_burst_of_refused_claims_is_told_once_a_tick() {
    // Client ticks heard together, each claiming the ground somewhere new: one send that tick.
    let (mut hub, rx) = standing_heard(vec![to(63.5, 0)]);
    hub.set_anticheat(quiet());
    claim_the_ground(&mut hub, Vec::new());
    let _ = sent(&rx);
    next_tick(&mut hub, 1);
    let tick_end = || S::ClientTickEnd(horizon_protocol::packets::Empty);
    let burst = vec![
        to(63.0, 1),
        tick_end(),
        to(62.0, 1),
        tick_end(),
        to(61.0, 1),
    ];
    claim_the_ground(&mut hub, burst);
    assert_eq!(hub.guests[0].position, [0.0, 61.0, 0.0], "all three moved");
    assert_eq!(corrected(&rx), under(62));
    // The next tick, told again.
    next_tick(&mut hub, 1);
    claim_the_ground(&mut hub, vec![to(60.0, 1)]);
    assert_eq!(corrected(&rx), under(59));
}

#[test]
fn a_refused_claim_after_a_floating_one_in_a_tick_is_told() {
    // A lagged burst: a claim that stood with nothing around the body, then one refused lower.
    // The refused one is told its cells too, and begins its repair.
    let (mut hub, rx) = standing_heard(Vec::new());
    hub.set_anticheat(quiet());
    hub.guests.update(0, |g| g.loading = false);
    let first = claim_the_ground(&mut hub, vec![on_the_ground(), to(63.0, 1)]);
    assert!(first > 0.9, "refused: {first}");
    let both: Vec<_> = under(63).into_iter().chain(under(62)).collect();
    assert_eq!(corrected(&rx), both);
    next_tick(&mut hub, 1);
    let again = claim_the_ground(&mut hub, vec![moved_to(0.5, 63.0, 1)]);
    assert!(again <= first, "in its repair's grace: {first} {again}");
}
