//! A hub container click the game owns. `Hub::container_click` used to run inside
//! `self.lan.as_mut()`, so nothing it called could reach the game: a hook fired in the middle
//! of a click had no `&Game` to be given. Here the game lifts the host out of itself for the
//! click, so the click code and the game are separate values and the game is whole while the
//! hub runs.
use super::*;
use crate::game::native_menus::open_menu_of;

impl Game<'_> {
    /// Run `f` with the LAN host taken out of `self.lan`, then put it back. `f` is given the whole
    /// game (`self.lan` is `None` while it runs) and the host. The host is restored on every
    /// path, including a panic in `f`, which is then propagated: no borrow of the host outlives
    /// the call and the game is not left without it. `None` when there is no host to lift,
    /// which includes a call made while the host is already lifted.
    pub(in crate::game) fn with_lan_lifted<R>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut LanHost) -> R,
    ) -> Option<R> {
        let mut host = self.lan.take()?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self, &mut host)));
        debug_assert!(self.lan.is_none(), "a lifted LAN host was replaced");
        self.lan = Some(host);
        match result {
            Ok(result) => Some(result),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// The mods' `container_click` for a click in the guest's inventory menu (window 0) or open
    /// block container menu: true when a mod canceled it. The click then changes nothing and the
    /// whole menu with the cursor goes back to the client (`sendAllDataToRemote`). A native mod's
    /// menu, a drag (click type 5), a spectator's or a dead player's click and every window the hub
    /// does not run are not asked.
    pub(super) fn lan_container_click_vetoed(
        &mut self,
        conn: u32,
        p: &play::ContainerClick,
    ) -> bool {
        // ClickType.QUICK_CRAFT: a drag is told at no step.
        if p.input == 5 || !mod_api::__private::listened(mod_api::HookId::ContainerClick) {
            return false;
        }
        let Some(host) = self.lan.as_ref() else {
            return false;
        };
        let Some(g) = host.hub.guest(conn) else {
            return false;
        };
        if g.spectator() || g.dead {
            return false;
        }
        let slot = i32::from(p.slot);
        let at = usize::try_from(slot).ok();
        let clicked = if p.container == 0 {
            at.and_then(|s| g.menu_sent.get(s).cloned().flatten())
        } else {
            match g.menu.as_ref().filter(|m| {
                m.window == p.container && m.slots != horizon_client::lan::menu::Slots::Native
            }) {
                Some(m) => at.and_then(|s| m.sent.get(s).cloned().flatten()),
                None => return false,
            }
        };
        let (uuid, carried) = (g.uuid, g.carried.clone());
        let mut canceled = false;
        let Ok(api_carried) = carried
            .as_ref()
            .map(crate::game::api_values::TryIntoApi::try_into_api)
            .transpose()
        else {
            return false;
        };
        let Ok(api_clicked) = clicked
            .as_ref()
            .map(crate::game::api_values::TryIntoApi::try_into_api)
            .transpose()
        else {
            return false;
        };
        self.as_guest(conn, |game| {
            game.native_container_click(mod_api::__private::ContainerClickCall {
                player: uuid,
                window: p.container,
                slot,
                button: i32::from(p.button),
                mode: p.input,
                carried: api_carried.as_ref(),
                clicked: api_clicked.as_ref(),
                canceled: &mut canceled,
            });
        });
        if !canceled {
            return false;
        }
        let Some(host) = self.lan.as_mut() else {
            return true;
        };
        if p.container == 0 {
            if let Some(gi) = host.hub.guests.iter().position(|g| g.conn == conn) {
                host.hub.send_inventory(gi);
            }
        } else {
            host.hub.resend_menu(conn, p.container, &self.world);
        }
        true
    }

    /// `ServerGamePacketListenerImpl.handleContainerClick` for the guest `conn`: the hub's
    /// click, run with the host lifted out of the game. Returns the stacks the click threw out.
    pub(super) fn lan_hub_click(
        &mut self,
        conn: u32,
        p: &play::ContainerClick,
    ) -> (
        Vec<ItemStack>,
        Option<horizon_client::lan::containers::ObservedClick>,
    ) {
        self.with_lan_lifted(|game, host| {
            // The game is lent to the click as the mods' `menu_slot_rules` (their read-only `Host`).
            // `self.lan` is `None` meanwhile: what a hook reads of the LAN host answers as if none
            // were open.
            let rules = ItemRules(
                world_items!(game),
                &world_stations!(game).enchantments,
                Some(&*game),
            );
            let Some(mut prepared) = host.hub.prepare_click(conn, p, &game.world) else {
                return (Vec::new(), None, None);
            };
            let before = prepared.container().map(<[_]>::to_vec);
            // The game is whole here: `game` can be read or written while the hub clicks.
            let (outcome, observed) =
                host.hub
                    .run_click_observed(&mut prepared, p, &rules, &game.world, |id| {
                        game.known_resident_entity_uuid_at(game.dim.key(), id)
                            .map(horizon_client::lan::playerdata::ints_uuid)
                    });
            let takes = match (&before, prepared.container()) {
                (Some(before), Some(after)) => slot_takes(before, after),
                _ => Vec::new(),
            };
            let heard = if takes.is_empty() {
                None
            } else {
                let uuid = host.hub.guest(conn).map(|g| g.uuid);
                let menu = open_menu_of(host, conn).map(|(_, menu, pos)| (menu.to_owned(), pos));
                uuid.zip(menu)
            };
            let thrown = host.hub.finish_click(prepared, p, &mut game.world, outcome);
            if let Some(observed) = &observed {
                observed.mark_reidentified_chunks(&mut game.world);
            }
            (thrown, heard.map(|heard| (heard, takes)), observed)
        })
        .map(|(thrown, heard, observed)| {
            if let Some(((player, (menu, pos)), takes)) = heard {
                for (slot, taken, left) in takes {
                    self.native_menu_slot_take(player, &menu, pos, slot, &taken, left.as_ref());
                }
            }
            (thrown, observed)
        })
        .unwrap_or_default()
    }
}

/// The stacks a click took out of a menu's own slots (`Slot.onTake`): each slot that emptied,
/// became another item, or shrank with its components unchanged, with what left it and what
/// stayed. A stack that keeps its item and changes its components in place (a bundle filled or
/// emptied in its slot) is not a take, nor is a slot that only grew or kept its stack.
fn slot_takes(
    before: &[Option<ItemStack>],
    after: &[Option<ItemStack>],
) -> Vec<(i32, ItemStack, Option<ItemStack>)> {
    let mut takes = Vec::new();
    for (slot, (was, now)) in before.iter().zip(after).enumerate() {
        let Some(was) = was else { continue };
        let taken = match now {
            Some(now) if now.item == was.item => {
                if now.count >= was.count || !now.same_item_same_components(was) {
                    continue;
                }
                let mut taken = was.clone();
                taken.count = was.count - now.count;
                taken
            }
            _ => was.clone(),
        };
        takes.push((slot as i32, taken, now.clone()));
    }
    takes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_take_is_what_left_a_slot() {
        let stone = |n| Some(ItemStack::new("minecraft:stone", n));
        let dirt = Some(ItemStack::new("minecraft:dirt", 1));
        let before = [stone(10), stone(10), stone(10), None, stone(5)];
        let after = [stone(4), None, dirt.clone(), stone(3), stone(8)];
        let takes = slot_takes(&before, &after);
        let told: Vec<_> = takes
            .iter()
            .map(|(slot, taken, left)| (*slot, taken.count, left.as_ref().map(|l| l.count)))
            .collect();
        assert_eq!(told, [(0, 6, Some(4)), (1, 10, None), (2, 10, Some(1))]);
    }

    #[test]
    fn a_bundle_filled_in_its_slot_is_not_a_take() {
        let empty = ItemStack::new("minecraft:bundle", 1);
        let mut filled = empty.clone();
        filled.data_mut().bundle_contents = vec![ItemStack::new("minecraft:stone", 3)];
        let (before, after) = ([Some(empty.clone())], [Some(filled.clone())]);
        assert!(slot_takes(&before, &after).is_empty());
        assert!(slot_takes(&after, &before).is_empty());
    }
}

#[cfg(test)]
mod provenance_tests {
    use crate::game::native_player_death::tests::new_guest;
    use horizon_client::{
        containers::BlockEntity,
        items::ItemStack,
        lan::{
            playerdata,
            provenance::{ProvenanceHost, maybe_disk_codec},
        },
        save,
    };
    use horizon_core::provenance::{
        Actor, AlertKind, Cause, Flush, Held, Loaded, Location, Pass, Place, Sink, Transaction,
    };
    use std::{path::Path, sync::Arc};

    const PLAYER: u128 = 123;
    const CHUNK: Place = Place::Chunk {
        dim: 0,
        cx: 0,
        cz: 0,
    };
    const PLAYER_FILE: Place = Place::Player(PLAYER);
    const CHEST: Location = Location::Block {
        dim: 0,
        pos: [0, 64, 0],
        slot: 0,
    };
    const PLAYER_SLOT: Location = Location::PlayerSlot {
        player: PLAYER,
        slot: 0,
    };
    const ACTOR: Actor = Actor::Player {
        uuid: PLAYER,
        creative: false,
        op: 0,
    };

    fn ledger(root: &Path) -> (Arc<dyn Sink>, ProvenanceHost) {
        let Loaded::Active(sink) = horizon_antidupe::load_from_server_toml(
            "[antidupe]\nenabled = true\ntrack = 'all'\nlog = ''",
            root,
        ) else {
            panic!("ledger failed to open")
        };
        (sink.clone(), ProvenanceHost::new(sink))
    }

    fn maximum(stack: &ItemStack) -> u32 {
        match stack.item.as_ref() {
            "minecraft:diamond" => 64,
            _ => 1,
        }
    }

    fn held(host: &mut ProvenanceHost, at: Location, stack: &mut ItemStack) -> Vec<Held> {
        let mut view = host.hygiene_and_collect(&maximum);
        view.stack(at, stack);
        view.finish()
    }

    fn move_item(host: &ProvenanceHost, before: &[Held], after: &[Held]) {
        host.transaction(&Transaction {
            tick: 2,
            actor: ACTOR,
            cause: Cause::Click { menu: 1, mode: 1 },
            closed: true,
            before,
            after,
            destroyed: &[],
        });
    }

    #[test]
    fn provenance_a_stale_player_file_conflicts_with_the_saved_destination() {
        let dir = tempfile::tempdir().unwrap();
        let (sink, mut host) = ledger(dir.path());
        let mut guest = new_guest(1, PLAYER);
        let mut sword = ItemStack::new("minecraft:netherite_sword", 1);
        let before = held(&mut host, PLAYER_SLOT, &mut sword);
        host.census(1, Pass::Load, PLAYER_FILE, &before);
        guest.inventory[0] = Some(sword.clone());
        assert!(playerdata::save_disk(&guest, dir.path(), true));
        let file = playerdata::path(dir.path(), PLAYER);
        let stale = std::fs::read(&file).unwrap();
        let after = held(&mut host, CHEST, &mut sword);
        move_item(&host, &before, &after);
        host.census(3, Pass::Save, CHUNK, &after);
        guest.inventory[0] = None;
        assert!(playerdata::save_disk(&guest, dir.path(), true));
        host.census(3, Pass::Save, PLAYER_FILE, &[]);
        host.census(3, Pass::Unload, PLAYER_FILE, &[]);
        sink.flush(Flush::Save);

        std::fs::write(file, stale).unwrap();
        assert!(playerdata::load_disk(
            &mut guest,
            dir.path(),
            &Default::default(),
            true
        ));
        let restored = guest.inventory[0].as_mut().unwrap();
        assert!(restored.stack_id.same_id(sword.stack_id));
        let stale = held(&mut host, PLAYER_SLOT, restored);
        host.census(4, Pass::Load, PLAYER_FILE, &stale);
        let mut alerts = Vec::new();
        sink.alerts(&mut alerts);
        assert!(
            alerts.iter().any(|alert| {
                matches!(
                    alert.kind,
                    AlertKind::Resurrection | AlertKind::LocationCollision
                )
            }),
            "{alerts:?}"
        );
    }

    #[test]
    fn provenance_a_stale_chunk_item_resurrects_after_a_durable_save_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let (sink, mut host) = ledger(dir.path());
        let mut sword = ItemStack::new("minecraft:netherite_sword", 1);
        let before = held(&mut host, CHEST, &mut sword);
        host.census(1, Pass::Load, CHUNK, &before);
        let chest = BlockEntity::Chest(vec![Some(sword.clone())]);
        let path = dir.path().join("chest.dat");
        save::write_dat(
            &path,
            maybe_disk_codec(true, || {
                save::block_entity_encode::encode((0, 64, 0), &chest, "minecraft:chest")
            }),
        )
        .unwrap();
        let after = held(&mut host, PLAYER_SLOT, &mut sword);
        move_item(&host, &before, &after);
        host.census(3, Pass::Save, CHUNK, &[]);
        host.census(3, Pass::Unload, CHUNK, &[]);
        sink.flush(Flush::Save);

        let tag = save::read_dat(&path).unwrap();
        let (_, mut chest) = maybe_disk_codec(true, || save::decode_block_entity(&tag)).unwrap();
        let stale = held(&mut host, CHEST, chest.slots_mut()[0].as_mut().unwrap());
        host.census(4, Pass::Load, CHUNK, &stale);
        let mut alerts = Vec::new();
        sink.alerts(&mut alerts);
        assert!(
            alerts
                .iter()
                .any(|alert| matches!(alert.kind, AlertKind::Resurrection)),
            "{alerts:?}"
        );
    }

    #[test]
    fn provenance_count_checks_cover_caps_and_closed_survival_totals() {
        let dir = tempfile::tempdir().unwrap();
        let (sink, mut host) = ledger(dir.path());
        let inflated = held(
            &mut host,
            CHEST,
            &mut ItemStack::new("minecraft:totem_of_undying", 2),
        );
        host.census(1, Pass::Load, CHUNK, &inflated);
        let mut diamonds = ItemStack::new("minecraft:diamond", 10);
        let before = held(&mut host, PLAYER_SLOT, &mut diamonds);
        host.census(1, Pass::Load, PLAYER_FILE, &before);
        diamonds.count = 12;
        let after = held(&mut host, PLAYER_SLOT, &mut diamonds);
        move_item(&host, &before, &after);

        let mut alerts = Vec::new();
        sink.alerts(&mut alerts);
        let items: Vec<_> = alerts
            .iter()
            .filter_map(|a| matches!(a.kind, AlertKind::CountInflation).then_some(a.item.as_ref()))
            .collect();
        assert_eq!(items, ["minecraft:totem_of_undying", "minecraft:diamond"]);
    }

    #[test]
    fn provenance_adopts_legacy_slots_idempotently_in_a_previously_saved_holder() {
        let dir = tempfile::tempdir().unwrap();
        let (sink, mut host) = ledger(dir.path());
        host.census(1, Pass::Save, CHUNK, &[]);
        let mut item = ItemStack::new("minecraft:netherite_sword", 1);
        let adopted = held(&mut host, CHEST, &mut item);
        host.census(2, Pass::Load, CHUNK, &adopted);
        assert!(item.stack_id.is_tracked());
        let stable = held(&mut host, CHEST, &mut item);
        host.census(3, Pass::Load, CHUNK, &stable);
        host.census(4, Pass::Save, CHUNK, &stable);
        host.census(5, Pass::Save, CHUNK, &stable);
        let mut alerts = Vec::new();
        sink.alerts(&mut alerts);
        assert!(alerts.is_empty(), "{alerts:?}");
    }
    fn held_for_chunk(host: &mut ProvenanceHost) -> Vec<Held> {
        held(
            host,
            Location::Entity { uuid: 45, slot: 0 },
            &mut ItemStack::new("minecraft:diamond_sword", 1),
        )
    }

    #[test]
    fn provenance_logout_vehicle_cargo_round_trips_in_the_player_census() {
        use horizon_core::{geometry::Vec3, nbt::Tag, provenance::StackId};
        let dir = tempfile::tempdir().unwrap();
        let (sink, mut host) = ledger(dir.path());
        let mut guest = new_guest(1, PLAYER);
        let mut sword = ItemStack::new("minecraft:diamond_sword", 1);
        sword.stack_id = StackId::from_raw(sink.reserve(1).start);
        let boat_uuid = [1, 2, 3, 4];
        let boat = maybe_disk_codec(true, || {
            horizon_client::entity_nbt::boat_to_nbt(
                "minecraft:oak_chest_boat",
                Vec3::new(0.5, 64.0, 0.5),
                Vec3::default(),
                [0.0; 2],
                (false, 0.0),
                boat_uuid,
                None,
                Some(&[Some(sword.clone())]),
            )
        });
        guest.saved = Some(Tag::compound([(
            "RootVehicle",
            Tag::compound([
                ("Attach", Tag::IntArray(boat_uuid.to_vec())),
                ("Entity", boat),
            ]),
        )]));
        let mut view = host.census_view(&maximum);
        view.player(&mut guest, true, false);
        view.saved_vehicle(&mut guest);
        let held = view.finish();
        assert_eq!(held.len(), 1);
        assert!(held[0].id.same_id(sword.stack_id));
        assert!(playerdata::save_disk(&guest, dir.path(), true));
        host.census(1, Pass::Save, PLAYER_FILE, &held);
        host.census(1, Pass::Unload, PLAYER_FILE, &held);
        assert!(!format!("{:?}", playerdata::player_tag(&guest)).contains("horizon:stack_id"));

        let mut restored = new_guest(1, PLAYER);
        assert!(playerdata::load_disk(
            &mut restored,
            dir.path(),
            &Default::default(),
            true
        ));
        let mut view = host.census_view(&maximum);
        view.saved_vehicle(&mut restored);
        let cargo = view.finish();
        assert!(cargo[0].id.same_id(sword.stack_id));
        host.census(2, Pass::Load, PLAYER_FILE, &cargo);
        // The vehicle is now reconstructed under the entity chunk, whose
        // last snapshot predates the player's login.
        let chunk = Place::EntityChunk {
            dim: 0,
            cx: 0,
            cz: 0,
        };
        let unrelated = held_for_chunk(&mut host);
        host.census(1, Pass::Save, chunk, &unrelated);
        let mut group = unrelated;
        group.extend(cargo);
        host.census(3, Pass::Load, chunk, &group);
        let mut alerts = Vec::new();
        sink.alerts(&mut alerts);
        assert!(alerts.is_empty(), "{alerts:?}");
    }
}
