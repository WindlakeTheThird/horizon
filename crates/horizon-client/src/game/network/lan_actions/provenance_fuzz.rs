//! A seeded fuzz of real play against the real ledger with `track = "valuables"` and
//! `mode = "quarantine"`. Every step is a packet, a command or a server call a guest's turn
//! makes; after each one the test checks that the ledger raised nothing, that no ID exists
//! twice, that every held stack is still whole and with its holder, and that nothing sent to
//! a client carries an ID.
//!
//! `ANTIDUPE_FUZZ_STEPS` sets the step count and `ANTIDUPE_FUZZ_SEED` the seed.
//! `ANTIDUPE_FUZZ_TRACK=all` gives every stack an ID, stackable ones too.
#![cfg(test)]

use super::*;
use crate::game::native_guest_turn_tests::with_guests;
use crate::game::native_inventories::NativeInventoryKind;
use horizon_client::lan::{Out, PlayerSender, playerdata};
use horizon_core::provenance::{
    Actor, Alert, Census, Flush, Held, Loaded, Minted, Pass, Policy, Query, Report, Sink, StackId,
    Transaction, Verdict,
};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    sync::{Arc, Mutex, atomic::AtomicUsize, mpsc::Receiver},
};

/// Its two high bytes make an ID's raw form easy to find in a packet.
const INSTANCE: u16 = 0xabc;
const CHESTS: [(i32, i32, i32); 2] = [(4, 64, 5), (2, 64, 5)];
const FURNACE: (i32, i32, i32) = (4, 64, 7);
/// Stone for a guest to place a block on, and the block's place.
const FLOOR: [i32; 3] = [3, 63, 7];
const PLACED: (i32, i32, i32) = (3, 64, 7);
/// Where `/clone` copies the first chest to.
const CLONE: (i32, i32, i32) = (6, 64, 5);
/// A player who is never on the server: only their file holds their inventories.
const AWAY: u128 = 42;
/// Under the second chest, which it empties.
const HOPPER: (i32, i32, i32) = (2, 63, 5);
const BREWING: (i32, i32, i32) = (3, 64, 3);
const CRAFTER: (i32, i32, i32) = (4, 64, 3);
/// The blocks whose menus keep their slots with the player, the brewing stand and the crafter.
const STATIONS: [(&str, (i32, i32, i32)); 11] = [
    ("crafting_table", (0, 64, 3)),
    ("anvil", (1, 64, 3)),
    ("grindstone", (2, 64, 3)),
    ("brewing_stand", BREWING),
    ("crafter", CRAFTER),
    ("smithing_table", (5, 64, 3)),
    ("beacon", (6, 64, 3)),
    ("stonecutter", (2, 64, 7)),
    ("loom", (1, 64, 7)),
    ("enchanting_table", (5, 64, 7)),
    ("cartography_table", (6, 64, 7)),
];
const ITEMS: [(&str, u32); 14] = [
    ("minecraft:netherite_ingot", 64),
    ("minecraft:blaze_powder", 64),
    ("minecraft:oak_planks", 64),
    ("minecraft:enchanted_golden_apple", 64),
    ("minecraft:netherite_sword", 1),
    ("minecraft:totem_of_undying", 1),
    ("minecraft:diamond_pickaxe", 1),
    ("minecraft:purple_shulker_box", 1),
    ("minecraft:bundle", 1),
    ("minecraft:diamond", 64),
    ("minecraft:stone", 64),
    ("minecraft:coal", 64),
    ("minecraft:raw_iron", 64),
    ("minecraft:ender_pearl", 16),
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// The real ledger, with every alert it hands the hub kept for the test.
struct Recorder {
    inner: Arc<dyn Sink>,
    alerts: Mutex<Vec<Alert>>,
}

impl Sink for Recorder {
    fn policy(&self) -> Policy {
        self.inner.policy()
    }
    fn reserve(&self, count: u32) -> Range<u64> {
        self.inner.reserve(count)
    }
    fn transaction(&self, t: &Transaction<'_>) -> Verdict {
        self.inner.transaction(t)
    }
    fn census(&self, c: &Census<'_>) {
        self.inner.census(c);
    }
    fn census_vehicle_restore(&self, c: &Census<'_>, player: u128, imported: &[Held]) {
        self.inner.census_vehicle_restore(c, player, imported);
    }
    fn alerts(&self, out: &mut Vec<Alert>) {
        let from = out.len();
        self.inner.alerts(out);
        self.alerts.lock().unwrap().extend_from_slice(&out[from..]);
    }
    fn alert_level(&self) -> u8 {
        self.inner.alert_level()
    }
    fn minted(&self, m: &Minted) {
        self.inner.minted(m);
    }
    fn query(&self, ticket: u64, q: &Query) -> Report {
        self.inner.query(ticket, q)
    }
    fn query_as(&self, ticket: u64, query: &Query, tick: u64, actor: Actor) -> Report {
        self.inner.query_as(ticket, query, tick, actor)
    }
    fn reports(&self, out: &mut Vec<(u64, Report)>) {
        self.inner.reports(out);
    }
    fn standing(&self, out: &mut Vec<(StackId, bool)>) {
        self.inner.standing(out);
    }
    fn flush(&self, why: Flush) {
        self.inner.flush(why);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Owner {
    Guest(u32),
    Away,
    Block((i32, i32, i32)),
    Ground(u32),
}

/// A held ID's holder and the whole top-level stack around it.
#[derive(Clone, Debug, PartialEq)]
struct Custody {
    owner: Owner,
    item: String,
    count: u32,
    ids: Vec<u64>,
}

fn ids(stack: &ItemStack) -> Vec<u64> {
    let mut ids = Vec::new();
    stack.visit_provenance(&mut |id| ids.push(id.raw()));
    ids
}

/// Every top-level stack a player or the world holds, with the slot it is in.
fn placed(game: &Game<'_>) -> Vec<(Owner, String, ItemStack)> {
    let mut out = Vec::new();
    for guest in &game.lan.as_ref().unwrap().hub.guests {
        let owner = Owner::Guest(guest.conn);
        let named = |name: &'static str| move |(slot, stack)| (format!("{name}[{slot}]"), stack);
        let slots = (guest.inventory.iter().enumerate().map(named("inventory")))
            .chain(guest.armor.iter().enumerate().map(named("armor")))
            .chain(
                std::iter::once(&guest.offhand)
                    .enumerate()
                    .map(named("offhand")),
            )
            .chain(
                std::iter::once(&guest.carried)
                    .enumerate()
                    .map(named("cursor")),
            )
            .chain(guest.craft_grid.iter().enumerate().map(named("craft_grid")))
            .chain(guest.ender_items.iter().enumerate().map(named("ender")));
        for (slot, stack) in slots {
            if let Some(stack) = stack {
                out.push((owner, slot, stack.clone()));
            }
        }
        for (slot, stack) in guest.retained_inputs.iter().enumerate() {
            out.push((owner, format!("retained_inputs[{slot}]"), stack.clone()));
        }
    }
    out
}

/// Every top-level stack a player or the world holds.
fn stacks(game: &Game<'_>) -> Vec<(Owner, ItemStack)> {
    let mut out: Vec<_> = placed(game)
        .into_iter()
        .map(|(owner, _, stack)| (owner, stack))
        .collect();
    for (&pos, entity) in &game.world.block_entities {
        let slots = entity.slots().iter().flatten();
        out.extend(slots.map(|stack| (Owner::Block(pos), stack.clone())));
    }
    for item in &game.dropped {
        out.push((Owner::Ground(item.id), item.stack.clone()));
    }
    for kind in [NativeInventoryKind::Player, NativeInventoryKind::Ender] {
        let away = game.native_inventory(AWAY, kind).unwrap();
        out.extend(
            away.slots
                .into_iter()
                .flatten()
                .map(|stack| (Owner::Away, stack)),
        );
    }
    for (&conn, menus) in &game.lan.as_ref().unwrap().menus {
        let station = menus.station.as_ref().map(|station| &*station.menu);
        let table = menus.crafting.table.as_ref().map(|(_, _, menu, _)| &**menu);
        for menu in station.into_iter().chain(table) {
            // A result slot shows what the inputs make, which can carry an input's ID.
            let mut shown = Vec::new();
            for stack in (0..menu.slot_count() - 36).filter_map(|slot| menu.slot(slot)) {
                let ids = ids(stack);
                if ids.iter().all(|id| *id == 0 || !shown.contains(id)) {
                    out.push((Owner::Guest(conn), stack.clone()));
                }
                shown.extend(ids);
            }
        }
    }
    out
}

/// The window a guest's clicks go to: its ID, its state and the count of its own slots.
fn window(game: &Game<'_>, conn: u32) -> (i32, i32, usize) {
    let host = game.lan.as_ref().unwrap();
    let guest = host.hub.guest(conn).unwrap();
    let menus = host.menus.get(&conn);
    if let Some(menu) = &guest.menu {
        (menu.window, menu.state, menu.size)
    } else if let Some(station) = menus.and_then(|menus| menus.station.as_ref()) {
        (station.window, 0, station.menu.slot_count() - 36)
    } else if let Some((window, state, menu, _)) =
        menus.and_then(|menus| menus.crafting.table.as_ref())
    {
        (*window, *state, menu.slot_count() - 36)
    } else {
        (0, guest.menu_state, 9)
    }
}

struct Fuzz {
    rng: Rng,
    sink: Arc<Recorder>,
    wire: Vec<(u32, Receiver<Out>)>,
    held: BTreeMap<u64, Custody>,
    log: VecDeque<String>,
    stats: BTreeMap<&'static str, u64>,
    sequence: i32,
    scratch: tempfile::TempDir,
    wire_bytes: u64,
    /// The last step was a pickup or a mod's transfer: a whole held stack may go to a player.
    moved_whole: bool,
    /// The last step was an operator's: a command may move or remove what is held.
    operator: bool,
    /// The last step was a join: its packets carry the player's whole inventory.
    joined: bool,
}

impl Drop for Fuzz {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("gameplay fuzz failed; the last steps were:");
            for line in &self.log {
                eprintln!("  {line}");
            }
        }
    }
}

impl Fuzz {
    fn note(&mut self, line: String) {
        if self.log.len() == 80 {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }

    fn count(&mut self, what: &'static str) {
        *self.stats.entry(what).or_default() += 1;
    }

    fn conn(&mut self) -> u32 {
        [12, 13][self.rng.below(2)]
    }

    fn console(&mut self, game: &mut Game<'_>, command: &str) -> bool {
        self.note(format!("/{command}"));
        game.as_console_in_overworld(|game| game.run_command(command))
    }

    fn packet(&mut self, game: &mut Game<'_>, conn: u32, packet: play::Serverbound) {
        self.note(format!("guest{conn} {packet:?}"));
        game.lan_guest_packet(conn, packet);
        let index = game.guest_index(conn).unwrap();
        game.observe_finished_guest(index);
    }

    fn click(&mut self, game: &mut Game<'_>, conn: u32, slot: i16, button: i8, input: i32) {
        let (container, state, _) = window(game, conn);
        self.packet(
            game,
            conn,
            play::Serverbound::ContainerClick(play::ContainerClick {
                container,
                state,
                slot,
                button,
                input,
                changed: vec![],
                carried: None,
            }),
        );
    }

    /// A slot of the open window, biased to the slots that hold something held.
    fn slot(&mut self, game: &Game<'_>, conn: u32) -> i16 {
        let size = window(game, conn).2;
        if self.rng.chance(4) {
            return -999;
        }
        if self.rng.chance(35) {
            // The top rows: the container, or the crafting grid and armor.
            return self.rng.below(size) as i16;
        }
        let hotbar = self.rng.chance(40);
        let slot = if hotbar {
            27 + self.rng.below(9)
        } else {
            self.rng.below(27)
        };
        (size + slot) as i16
    }

    /// Whether the block at `pos` has a held ID in its slots.
    fn holds_in(&self, game: &Game<'_>, pos: (i32, i32, i32)) -> bool {
        game.world.block_entities.get(&pos).is_some_and(|entity| {
            let mut inside = entity.slots().iter().flatten().flat_map(ids);
            inside.any(|id| self.held.contains_key(&id))
        })
    }

    fn step(&mut self, game: &mut Game<'_>) {
        let before = placed(game);
        self.act(game);
        if before != placed(game) {
            self.count("steps_that_moved_a_stack");
        }
    }

    fn act(&mut self, game: &mut Game<'_>) {
        let conn = self.conn();
        match self.rng.below(130) {
            0..=8 => {
                let (item, max) = ITEMS[self.rng.below(ITEMS.len())];
                let count = 1 + self.rng.below(max.min(12) as usize);
                self.console(game, &format!("give guest{conn} {item} {count}"));
                self.count("give");
            }
            9..=11 => {
                // A shulker box or a bundle that already holds valuables, one level or two.
                let sword = r#"{id:"minecraft:netherite_sword"}"#;
                let totem = r#"{id:"minecraft:totem_of_undying"}"#;
                let bundle = format!(
                    r#"{{id:"minecraft:bundle",components:{{"minecraft:bundle_contents":[{sword},{{id:"minecraft:diamond",count:3}}]}}}}"#
                );
                let item = match self.rng.below(3) {
                    0 => format!("minecraft:bundle[minecraft:bundle_contents=[{sword},{totem}]]"),
                    1 => format!(
                        "minecraft:purple_shulker_box[minecraft:container=[{{slot:0,item:{sword}}},{{slot:5,item:{totem}}}]]"
                    ),
                    _ => format!(
                        "minecraft:purple_shulker_box[minecraft:container=[{{slot:2,item:{bundle}}},{{slot:3,item:{totem}}}]]"
                    ),
                };
                assert!(self.console(game, &format!("give guest{conn} {item}")));
                self.count("give_filled");
            }
            12..=39 => {
                let slot = self.slot(game, conn);
                let (button, input) = match self.rng.below(12) {
                    0..=3 => (self.rng.below(2) as i8, 0),
                    4..=5 => (self.rng.below(2) as i8, 1),
                    6..=7 => ([0, 1, 4, 8, 40][self.rng.below(5)], 2),
                    8..=9 => (self.rng.below(2) as i8, 4),
                    10 => (0, 6),
                    _ => (2, 3),
                };
                self.click(game, conn, slot, button, input);
                self.count(match input {
                    0 => "click_pickup",
                    1 => "click_quick_move",
                    2 => "click_swap",
                    4 => "click_throw",
                    6 => "click_pickup_all",
                    _ => "click_clone",
                });
            }
            40..=45 => {
                let right = self.rng.chance(50);
                let start = if right { 4 } else { 0 };
                self.click(game, conn, -999, start, 5);
                for _ in 0..1 + self.rng.below(4) {
                    let slot = self.slot(game, conn).max(0);
                    self.click(game, conn, slot, start + 1, 5);
                }
                self.click(game, conn, -999, start + 2, 5);
                self.count("click_quick_craft");
            }
            46..=53 => {
                let pos = if self.rng.chance(25) {
                    FURNACE
                } else {
                    CHESTS[self.rng.below(2)]
                };
                self.note(format!("guest{conn} opens {pos:?}"));
                game.lan_open_container(conn, pos);
                let index = game.guest_index(conn).unwrap();
                game.observe_finished_guest(index);
                self.count("open_menu");
            }
            54..=59 => {
                let container = window(game, conn).0;
                self.packet(
                    game,
                    conn,
                    play::Serverbound::ContainerClose(play::ContainerClose { container }),
                );
                self.count("close_menu");
            }
            60..=66 => {
                self.sequence += 1;
                let action = [3, 4, 6][self.rng.below(3)];
                self.packet(
                    game,
                    conn,
                    play::Serverbound::PlayerAction(play::PlayerAction {
                        action,
                        pos: [0; 3],
                        direction: 0,
                        sequence: self.sequence,
                    }),
                );
                self.count(if action == 6 { "swap_hands" } else { "drop" });
            }
            67..=73 => {
                for item in &mut game.dropped {
                    item.pickup_delay = 0;
                }
                self.note(format!("guest{conn} picks up"));
                let index = game.guest_index(conn).unwrap();
                game.guest_pickups(index);
                game.observe_finished_guest(index);
                self.moved_whole = true;
                self.count("pickup");
            }
            74..=77 => match self.rng.below(5) {
                4 => {
                    // Item entities fall, rest and merge with their neighbours.
                    self.note("ground ticks".into());
                    let before = game.dropped.len();
                    for _ in 0..3 {
                        game.tick_items();
                    }
                    self.count("ground_ticks");
                    if game.dropped.len() < before {
                        self.count("ground_stacks_merged");
                    }
                }
                0 => {
                    self.note("furnace tick".into());
                    if self.holds_in(game, FURNACE) {
                        self.count("furnace_tick_with_a_hold_inside");
                    }
                    game.tick_furnace(FURNACE).unwrap();
                    self.count("furnace_tick");
                }
                1 => {
                    // A hopper moves one item every eighth tick.
                    self.note("hopper ticks".into());
                    if self.holds_in(game, HOPPER) || self.holds_in(game, CHESTS[1]) {
                        self.count("hopper_ticks_beside_a_hold");
                    }
                    let inside =
                        |game: &Game<'_>| game.world.block_entities[&HOPPER].slots().to_vec();
                    let before = inside(game);
                    for _ in 0..9 {
                        game.world.game_time += 1;
                        game.tick_hopper(HOPPER);
                    }
                    self.count("hopper_ticks");
                    if before != inside(game) {
                        self.count("hopper_took_an_item");
                    }
                }
                2 => {
                    self.note("brewing stand tick".into());
                    if self.holds_in(game, BREWING) {
                        self.count("brewing_tick_with_a_hold_inside");
                    }
                    game.tick_brewing_stand(BREWING).unwrap();
                    self.count("brewing_tick");
                }
                _ => {
                    self.note("crafter tick".into());
                    if self.holds_in(game, CRAFTER) {
                        self.count("crafter_tick_with_a_hold_inside");
                    }
                    game.tick_crafter(CRAFTER);
                    self.count("crafter_tick");
                }
            },
            78..=83 => self.reload(game, conn),
            84..=91 => self.hold(game),
            92..=96 => self.release(game),
            97..=99 => {
                let index = game.guest_index(conn).unwrap();
                game.observe_finished_guest(index);
                self.count("turn");
            }
            100..=105 => {
                let slot = self.rng.below(9) as _;
                self.packet(
                    game,
                    conn,
                    play::Serverbound::SetCarriedItem(play::SetCarriedItem { slot }),
                );
                self.sequence += 1;
                let hand = self.rng.below(2) as _;
                self.packet(
                    game,
                    conn,
                    play::Serverbound::UseItem(play::UseItem {
                        hand,
                        yaw: 0.0,
                        pitch: 0.0,
                        sequence: self.sequence,
                    }),
                );
                self.count("use_item");
            }
            106..=112 => {
                let slot = self.rng.below(9) as _;
                self.packet(
                    game,
                    conn,
                    play::Serverbound::SetCarriedItem(play::SetCarriedItem { slot }),
                );
                // Onto the floor a block is placed; a station or the placed box opens its menu.
                let pos = match self.rng.below(6) {
                    0..=1 => FLOOR,
                    2 => [PLACED.0, PLACED.1, PLACED.2],
                    _ => {
                        let (x, y, z) = STATIONS[self.rng.below(STATIONS.len())].1;
                        self.count("use_on_a_station");
                        [x, y, z]
                    }
                };
                let stations = |game: &Game<'_>| {
                    let menus = &game.lan.as_ref().unwrap().menus;
                    menus
                        .values()
                        .filter(|menus| menus.station.is_some() || menus.crafting.table.is_some())
                        .count()
                };
                let open = stations(game);
                let placed = game.world.block_entities.contains_key(&PLACED);
                self.sequence += 1;
                self.packet(
                    game,
                    conn,
                    play::Serverbound::UseItemOn(play::UseItemOn {
                        hand: 0,
                        pos,
                        face: 1,
                        cursor: [0.5, 1.0, 0.5],
                        inside: false,
                        world_border: false,
                        sequence: self.sequence,
                    }),
                );
                self.count("use_item_on");
                if !placed && game.world.block_entities.contains_key(&PLACED) {
                    self.count("placed_a_shulker_box");
                }
                if stations(game) > open {
                    self.count("opened_a_station");
                }
            }
            113..=117 => self.native_move(game),
            118..=121 => {
                let item = ITEMS[self.rng.below(ITEMS.len())].0;
                let ([x, y, z], [a, b, c]) = (
                    [CHESTS[0].0, CHESTS[0].1, CHESTS[0].2],
                    [CLONE.0, CLONE.1, CLONE.2],
                );
                let command = match self.rng.below(9) {
                    0 => format!("clear guest{conn}"),
                    1..=2 => format!("clear guest{conn} {item}"),
                    3..=5 => format!("clone {x} {y} {z} {x} {y} {z} {a} {b} {c}"),
                    6 => format!("setblock {a} {b} {c} air"),
                    7 => format!("fill {a} {b} {c} {a} {b} {} chest", c + 1),
                    _ => format!("setblock {} {} {} air", PLACED.0, PLACED.1, PLACED.2),
                };
                let done = self.console(game, &command);
                self.operator = true;
                self.count(match command.split(' ').next().unwrap() {
                    "clear" => "command_clear",
                    "clone" if done => "command_clone",
                    "setblock" if done => "command_setblock",
                    "fill" if done => "command_fill",
                    _ => "command_failed",
                });
            }
            122..=124 => {
                if game.world.block_entities.contains_key(&PLACED) {
                    self.note("the placed box is broken".into());
                    game.destroy_block_dropping([PLACED.0, PLACED.1, PLACED.2])
                        .unwrap();
                    self.operator = true;
                    self.count("break_and_spill");
                }
            }
            125..=127 => self.rejoin(game, conn),
            _ => self.chunk_reload(game),
        }
    }

    /// A mod's transfer of one whole stack between two inventories: the guests' live ones
    /// and the away player's file.
    fn native_move(&mut self, game: &mut Game<'_>) {
        let kinds = [NativeInventoryKind::Player, NativeInventoryKind::Ender];
        let players = [12, 13, AWAY];
        let (from, to) = (players[self.rng.below(3)], players[self.rng.below(3)]);
        let (from_kind, to_kind) = (kinds[self.rng.below(2)], kinds[self.rng.below(2)]);
        let slots = game.native_inventory(from, from_kind).unwrap().slots;
        let filled: Vec<usize> = (0..slots.len()).filter(|&i| slots[i].is_some()).collect();
        if filled.is_empty() {
            return;
        }
        let slot = filled[self.rng.below(filled.len())];
        let expected = slots[slot].clone().unwrap();
        let moved = game.native_move_stack((from, from_kind, slot), &expected, (to, to_kind));
        self.note(format!(
            "mod moves player {from} {from_kind:?}[{slot}] to player {to} {to_kind:?}: {moved:?}"
        ));
        for conn in [12, 13] {
            let index = game.guest_index(conn).unwrap();
            game.observe_finished_guest(index);
        }
        self.moved_whole = true;
        self.count(match (&moved, from == AWAY, to == AWAY) {
            (Err(_), ..) => "native_move_refused",
            (Ok(()), false, false) => "native_move",
            (Ok(()), false, true) => "native_move_to_a_file",
            (Ok(()), true, _) => "native_move_from_a_file",
        });
    }

    /// The world still holds every item and every ID it held `before`. A census may give a
    /// stack that had no ID its first one, and a stackable stack that returns to an inventory
    /// may join another, whose ID the two then share.
    fn same_identities(game: &Game<'_>, before: &(Vec<u64>, BTreeMap<String, u64>), what: &str) {
        let (ids, items) = Self::identities(game);
        assert_eq!(before.1, items, "{what} changed the world's items");
        let lost: Vec<_> = before.0.iter().filter(|id| !ids.contains(id)).collect();
        assert!(
            lost.is_empty() || tracks_all(),
            "{what} lost the identities {lost:x?}"
        );
    }

    /// Every ID in the world, and the count of every item in top-level stacks.
    fn identities(game: &Game<'_>) -> (Vec<u64>, BTreeMap<String, u64>) {
        let (mut all, mut items) = (Vec::new(), BTreeMap::new());
        for (_, stack) in stacks(game) {
            all.extend(ids(&stack).into_iter().filter(|id| *id != 0));
            *items.entry(stack.item.to_string()).or_default() += u64::from(stack.count);
        }
        all.sort_unstable();
        (all, items)
    }

    /// The server's own leave and join: the player is saved to their file and unloaded, then
    /// loaded from it.
    fn rejoin(&mut self, game: &mut Game<'_>, conn: u32) {
        let before = Self::identities(game);
        self.note(format!("guest{conn} leaves and joins"));
        game.guest_disconnected(conn);
        let index = game.guest_index(conn).unwrap();
        let mut guest = game.lan.as_mut().unwrap().hub.guests.take_for_save(index);
        game.take_parent_vehicle(&mut guest);
        game.save_guest(&mut guest);
        let hub = &mut game.lan.as_mut().unwrap().hub;
        hub.guests.insert(index, guest);
        hub.update_guest(conn, |guest| {
            guest.placed = false;
            // Only the file can bring these back.
            guest.inventory.fill(None);
            guest.ender_items.fill(None);
        })
        .unwrap();
        game.lan_guest_joined(conn, &[], [3.0, 64.0, 5.0]);
        let index = game.guest_index(conn).unwrap();
        game.observe_finished_guest(index);
        Self::same_identities(game, &before, &format!("a leave and join of guest{conn}"));
        self.joined = true;
        self.count("leave_and_join");
    }

    /// The chunk's save and load: its block entities come back from the region file.
    fn chunk_reload(&mut self, game: &mut Game<'_>) {
        let before = Self::identities(game);
        self.note("the chunk is saved and loaded".into());
        let census = game.collect_chunk_provenance([(0, 0)]).unwrap();
        game.publish_provenance_census(Pass::Save, &census);
        let resident = game.world.chunks.get(&(0, 0)).unwrap();
        let chunks = game.with_entities([resident]);
        let (registry, biomes) = (game.pack.assets.registry, game.res.biomes());
        game.save.set_provenance(true);
        game.save.save(&chunks, registry, biomes).unwrap();
        let mut loaded = game.save.load(0, 0, registry, biomes).unwrap();
        game.world.block_entities.clear();
        game.world.install_chunk_block_entities(&mut loaded);
        game.world.chunks.insert((0, 0), Arc::new(loaded));
        let census = game.collect_chunk_provenance([(0, 0)]).unwrap();
        game.publish_provenance_census(Pass::Load, &census);
        Self::same_identities(game, &before, "the chunk's save and load");
        self.count("chunk_save_and_load");
    }

    /// A relog: the disconnect returns or retains the cursor, the player's file is written
    /// and read back, and the join gives a retained cursor back.
    fn reload(&mut self, game: &mut Game<'_>, conn: u32) {
        let before = Self::identities(game);
        let dir = self.scratch.path().to_owned();
        self.note(format!("guest{conn} relogs"));
        game.guest_disconnected(conn);
        let hub = &mut game.lan.as_mut().unwrap().hub;
        playerdata::directory(&dir);
        assert!(playerdata::save_disk(hub.guest(conn).unwrap(), &dir, true));
        hub.update_guest(conn, |guest| {
            assert!(playerdata::load_disk(
                guest,
                &dir,
                &Default::default(),
                true
            ));
        })
        .unwrap();
        let index = game.guest_index(conn).unwrap();
        game.guest_carried_back(index);
        game.observe_finished_guest(index);
        Self::same_identities(game, &before, &format!("a relog of guest{conn}"));
        self.count("save_load");
    }

    fn hold(&mut self, game: &mut Game<'_>) {
        let mut candidates: Vec<(Owner, u64)> = stacks(game)
            .iter()
            .flat_map(|(owner, stack)| ids(stack).into_iter().map(|id| (*owner, id)))
            .filter(|(_, id)| *id != 0 && !self.held.contains_key(id))
            .collect();
        // Half of the holds go to what no player carries, where machines and pickups reach.
        let loose = |(owner, _): &(Owner, u64)| matches!(owner, Owner::Block(_) | Owner::Ground(_));
        if self.rng.chance(50) && candidates.iter().any(loose) {
            candidates.retain(loose);
        }
        if candidates.is_empty() {
            return;
        }
        let (owner, id) = candidates[self.rng.below(candidates.len())];
        self.count(match owner {
            Owner::Block(_) => "hold_in_a_block",
            Owner::Ground(_) => "hold_on_the_ground",
            Owner::Guest(_) | Owner::Away => "hold_with_a_player",
        });
        let tick = game.lan.as_ref().unwrap().hub.ticks;
        let query = Query::Quarantine(StackId::from_raw(id));
        let report = self.sink.query_as(0, &query, tick, Actor::Server);
        self.note(format!("hold {id:#x}: {:?}", report.lines));
        assert!(report.lines[0].ends_with(" held."), "{:?}", report.lines);
        game.lan.as_mut().unwrap().hub.drain_provenance_alerts();
        let custody = custody(game, id).expect("the held ID is in the world");
        self.count(if custody.ids[0] == id {
            "hold_top_level"
        } else {
            "hold_nested"
        });
        self.held.insert(id, custody);
    }

    fn release(&mut self, game: &mut Game<'_>) {
        let Some(&id) = self.held.keys().nth(self.rng.below(self.held.len().max(1))) else {
            return;
        };
        let tick = game.lan.as_ref().unwrap().hub.ticks;
        let query = Query::Release(StackId::from_raw(id));
        let report = self.sink.query_as(0, &query, tick, Actor::Server);
        self.note(format!("release {id:#x}: {:?}", report.lines));
        assert!(report.lines[0].ends_with("released."), "{:?}", report.lines);
        game.lan.as_mut().unwrap().hub.drain_provenance_alerts();
        self.held.remove(&id);
        self.count("release");
    }

    fn check(&mut self, game: &mut Game<'_>) {
        let hub = &mut game.lan.as_mut().unwrap().hub;
        hub.drain_provenance_alerts();
        hub.ticks += 1;
        let alerts = std::mem::take(&mut *self.sink.alerts.lock().unwrap());
        assert!(alerts.is_empty(), "false alert on legal play: {alerts:#?}");

        let mut seen = BTreeMap::new();
        let placed = game.world.block_stack_id(PLACED).raw();
        if placed != 0 {
            seen.insert(placed, Owner::Block(PLACED));
        }
        for (owner, stack) in stacks(game) {
            for id in ids(&stack).into_iter().filter(|id| *id != 0) {
                if let Some(other) = seen.insert(id, owner) {
                    panic!("{id:#x} exists twice: with {other:?} and with {owner:?}");
                }
            }
        }
        let moved_whole = std::mem::take(&mut self.moved_whole);
        let operator = std::mem::take(&mut self.operator);
        let (mut moved, mut grown, mut removed) = (0, 0, Vec::new());
        for (&id, kept) in &mut self.held {
            let now = custody(game, id);
            if operator {
                match now {
                    Some(now) => *kept = now,
                    None => removed.push(id),
                }
                continue;
            }
            if moved_whole
                && let Some(now) = &now
                && matches!(now.owner, Owner::Guest(_) | Owner::Away)
                && now.owner != kept.owner
            {
                kept.owner = now.owner;
                moved += 1;
            }
            // More of its item may join a held stack: that takes nothing out of custody.
            if let Some(now) = &now
                && now.count > kept.count
            {
                kept.count = now.count;
                grown += 1;
            }
            assert_eq!(now.as_ref(), Some(&*kept), "held {id:#x} left its custody");
        }
        *self.stats.entry("held_stack_moved_whole").or_default() += moved;
        *self.stats.entry("held_stack_grew").or_default() += grown;
        for id in removed {
            self.held.remove(&id);
            self.count("held_removed_by_operator");
        }
        if !self.held.is_empty() {
            self.count("steps_with_a_hold");
        }

        // An ID is private to the server: neither its key nor its value reaches a client.
        let joined = std::mem::take(&mut self.joined);
        let high = (u64::from(INSTANCE) << 52).to_be_bytes();
        let (be, le) = (&high[..6], [0, 0, 0, 0, high[1], high[0]]);
        for (conn, wire) in &self.wire {
            while let Ok(out) = wire.try_recv() {
                let bodies = match out {
                    Out::Packet(body) => vec![body],
                    Out::Packets(bodies) => bodies,
                    Out::Disconnect(reason) => panic!("guest{conn} was disconnected: {reason:?}"),
                };
                for body in bodies {
                    self.wire_bytes += body.len() as u64;
                    if joined {
                        *self.stats.entry("packets_scanned_at_a_join").or_default() += 1;
                    }
                    *self.stats.entry("packets_scanned").or_default() += 1;
                    for needle in [&b"horizon:stack_id"[..], b"horizon:provenance", be, &le] {
                        assert!(
                            !body.windows(needle.len()).any(|window| window == needle),
                            "a packet to guest{conn} carries {needle:x?}: {body:x?}"
                        );
                    }
                }
            }
        }
    }
}

fn custody(game: &Game<'_>, id: u64) -> Option<Custody> {
    stacks(game).into_iter().find_map(|(owner, stack)| {
        let ids = ids(&stack);
        ids.contains(&id).then(|| Custody {
            owner,
            item: stack.item.to_string(),
            count: stack.count,
            ids,
        })
    })
}

fn tracks_all() -> bool {
    std::env::var("ANTIDUPE_FUZZ_TRACK").is_ok_and(|track| track == "all")
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "daily"]
fn provenance_fuzz_real_play_keeps_custody_and_raises_no_false_alert() {
    let seed = env("ANTIDUPE_FUZZ_SEED", 1);
    let steps = env("ANTIDUPE_FUZZ_STEPS", 400);
    with_guests(|game| {
        game.build_registries();
        game.set_allow_commands(true);
        // The fixture's guests took entity IDs 12 and 13 without the allocator knowing.
        game.next_entity = game.next_entity.max(1_000);
        game.world
            .chunks
            .insert((0, 0), Arc::new(horizon_client::chunk::Chunk::empty(0, 0)));
        game.block_ticks
            .add_empty_chunk(horizon_core::position::BlockPos::new(0, 0, 0).chunk())
            .unwrap();
        // A floor, so that what is dropped stays.
        assert!(game.run_command("fill 0 63 2 7 63 8 stone"));
        for (x, y, z) in CHESTS {
            assert!(game.run_command(&format!("setblock {x} {y} {z} chest")));
        }
        let (x, y, z) = FURNACE;
        assert!(game.run_command(&format!("setblock {x} {y} {z} furnace")));
        let (x, y, z) = HOPPER;
        assert!(game.run_command(&format!("setblock {x} {y} {z} hopper")));
        for (block, (x, y, z)) in STATIONS {
            assert!(game.run_command(&format!("setblock {x} {y} {z} {block}")));
        }
        // Players are saved to this test's own folder.
        game.world_root = game.save.root.clone();
        let away = playerdata::path(&game.world_root, AWAY);
        std::fs::create_dir_all(away.parent().unwrap()).unwrap();
        let empty = horizon_client::save::Level::default().player_tag();
        horizon_client::save::write_dat(&away, empty).unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let track = std::env::var("ANTIDUPE_FUZZ_TRACK").unwrap_or("valuables".into());
        let toml = format!(
            "[antidupe]\nenabled=true\ntrack='{track}'\nmode='quarantine'\nlog=''\ninstance={INSTANCE}"
        );
        let Loaded::Active(inner) = horizon_antidupe::load_from_server_toml(&toml, scratch.path())
        else {
            panic!("expected quarantine ledger")
        };
        let sink = Arc::new(Recorder {
            inner,
            alerts: Mutex::default(),
        });
        let hub = &mut game.lan.as_mut().unwrap().hub;
        hub.set_provenance(Some(sink.clone()));
        let mut wire = Vec::new();
        for conn in [12, 13] {
            let (tx, rx) = std::sync::mpsc::channel();
            hub.update_guest(conn, |guest| {
                guest.sender = PlayerSender::new(tx, Arc::new(AtomicUsize::new(0)));
            })
            .unwrap();
            wire.push((conn, rx));
        }
        game.refresh_provenance_commands();

        let mut fuzz = Fuzz {
            rng: Rng(seed),
            sink,
            wire,
            held: BTreeMap::new(),
            log: VecDeque::new(),
            stats: BTreeMap::new(),
            sequence: 0,
            scratch,
            wire_bytes: 0,
            moved_whole: false,
            operator: false,
            joined: false,
        };
        for step in 0..steps {
            fuzz.note(format!("step {step}"));
            fuzz.step(game);
            fuzz.check(game);
        }
        println!(
            "ANTIDUPE_GAMEPLAY_FUZZ track={track} seed={seed} steps={steps} wire_bytes={} {:?}",
            fuzz.wire_bytes, fuzz.stats
        );
        if steps >= 2_000 {
            for name in [
                "give",
                "give_filled",
                "steps_that_moved_a_stack",
                "click_pickup",
                "click_quick_move",
                "click_swap",
                "click_throw",
                "click_pickup_all",
                "click_quick_craft",
                "open_menu",
                "close_menu",
                "drop",
                "swap_hands",
                "pickup",
                "furnace_tick",
                "save_load",
                "hold_top_level",
                "hold_nested",
                "release",
                "steps_with_a_hold",
                "use_item",
                "use_item_on",
                "placed_a_shulker_box",
                "native_move",
                "command_clear",
                "command_clone",
                "command_setblock",
                "command_fill",
                "break_and_spill",
                "leave_and_join",
                "packets_scanned_at_a_join",
                "chunk_save_and_load",
                "hopper_ticks",
                "hopper_took_an_item",
                "ground_ticks",
                "hold_in_a_block",
                "hold_on_the_ground",
                "native_move_to_a_file",
                "native_move_from_a_file",
                "brewing_tick",
                "crafter_tick",
                "use_on_a_station",
                "opened_a_station",
            ] {
                assert!(
                    fuzz.stats.get(name).is_some_and(|&n| n > 0),
                    "{name} never ran"
                );
            }
            assert!(fuzz.wire_bytes > 0);
        }
    });
}
