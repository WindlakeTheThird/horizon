//! Crash teardown saves a player whose turn a panic interrupted with the world, both as the
//! panic left them: what that player moved between their inventory and the world since their
//! file was last written is in exactly one save, a deposit in the world's and a withdrawal in
//! theirs.
use super::*;

/// Every diamond in the guests' inventories and in the chest.
fn diamonds(game: &Game<'_>) -> u32 {
    let is = |stack: &&ItemStack| &*stack.item == "minecraft:diamond";
    let host = game.lan.as_ref().unwrap();
    let held: u32 = (host.hub.guests.iter())
        .flat_map(|guest| guest.inventory.iter().flatten().filter(is))
        .map(|stack| stack.count)
        .sum();
    let chest = block_stacks(game).into_iter().filter(|(pos, _)| *pos == CHESTS[0]);
    held + chest.map(|(_, stack)| stack).filter(|stack| is(&stack)).map(|s| s.count).sum::<u32>()
}

/// The server's save, as a dedicated server makes it: the world and every placed player.
fn save(game: &mut Game<'_>) {
    use crate::game::execution_role::ExecutionRole;
    let role = std::mem::replace(
        &mut game.options.execution_role,
        ExecutionRole::DedicatedServer,
    );
    game.save_game().unwrap();
    game.options.execution_role = role;
}

/// The restart: guest 12 from their file, the chest from the chunk's save.
fn restart(game: &mut Game<'_>) {
    let hub = &mut game.lan.as_mut().unwrap().hub;
    hub.update_guest(12, |guest| {
        guest.placed = false;
        guest.inventory.fill(None);
    })
    .unwrap();
    game.lan_guest_joined(12, &[], [3.0, 64.0, 5.0]);
    let (registry, biomes) = (game.pack.assets.registry, game.res.biomes());
    let mut loaded = game.save.load(0, 0, registry, biomes).unwrap();
    game.world.block_entities.clear();
    game.world.install_chunk_block_entities(&mut loaded);
    game.world.chunks.insert((0, 0), Arc::new(loaded));
}

/// Guest 12 moves the stack in their first hotbar slot, or the chest's first slot, with a
/// shift-click: a deposit or a withdrawal.
fn shift_click(game: &mut Game<'_>, slot: i16) {
    let (container, state, _) = window(game, 12);
    let click = play::ContainerClick {
        container,
        state,
        slot,
        button: 0,
        input: 1,
        changed: vec![],
        carried: None,
    };
    game.lan_guest_packet(12, play::Serverbound::ContainerClick(click));
}

fn panic_in_a_turn_then_crash(game: &mut Game<'_>) {
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        game.as_guest(12, |_| panic!("a bug in guest 12's turn"))
    }));
    assert!(panic.is_err());
    assert!(game.keep_interrupted_players().is_none());
    save(game);
    restart(game);
}

fn world(game: &mut Game<'_>) {
    game.build_registries();
    game.set_allow_commands(true);
    game.world
        .chunks
        .insert((0, 0), Arc::new(horizon_client::chunk::Chunk::empty(0, 0)));
    game.block_ticks
        .add_empty_chunk(horizon_core::position::BlockPos::new(0, 0, 0).chunk())
        .unwrap();
    assert!(game.run_command("fill 0 63 0 15 63 15 stone"));
    let (x, y, z) = CHESTS[0];
    assert!(game.run_command(&format!("setblock {x} {y} {z} chest")));
    game.world_root = game.save.root.clone();
}

#[test]
#[ignore = "daily"]
fn a_crash_in_a_players_turn_neither_duplicates_nor_loses_what_they_deposited() {
    horizon_client::random_source::repeat_seeds(1, || {
        with_guests(|game| {
            world(game);
            assert!(game.run_command("item replace entity guest12 hotbar.0 with diamond 64"));
            save(game);
            assert!(game.lan_open_container(12, CHESTS[0]));
            shift_click(game, Fuzz::window_slot(game, 12, 0));
            assert_eq!(diamonds(game), 64);
            panic_in_a_turn_then_crash(game);
            assert_eq!(diamonds(game), 64, "the deposit is in the chest and in the file");
        });
    });
}

#[test]
#[ignore = "daily"]
fn a_crash_in_a_players_turn_neither_duplicates_nor_loses_what_they_withdrew() {
    horizon_client::random_source::repeat_seeds(1, || {
        with_guests(|game| {
            world(game);
            let (x, y, z) = CHESTS[0];
            let fill = format!("item replace block {x} {y} {z} container.0 with diamond 64");
            assert!(game.run_command(&fill));
            save(game);
            assert!(game.lan_open_container(12, CHESTS[0]));
            shift_click(game, 0);
            assert_eq!(diamonds(game), 64);
            panic_in_a_turn_then_crash(game);
            assert_eq!(diamonds(game), 64, "the withdrawal is in neither save");
        });
    });
}
