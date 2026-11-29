use super::*;
use crate::{
    ledger::{ActiveEntry, LocationKey, PlaceKey},
    wal::{self, RecordKind},
};
use horizon_core::provenance::{
    Actor, Alert, AlertKind, Cause, Census, Flush, Held, Location, Origin, Pass, Place, Sink,
    StackId, Transaction, Verdict,
};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

const ENABLED: &str = "[antidupe]\nenabled = true\nlog = \"\"";
const SURVIVAL: Actor = Actor::Player {
    uuid: 1,
    creative: false,
    op: 0,
};
const CREATIVE: Actor = Actor::Player {
    uuid: 1,
    creative: true,
    op: 2,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "horizon-antidupe-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create scratch folder: {err}"),
            }
        }
    }

    fn world(&self) -> PathBuf {
        self.0.join("world")
    }

    fn storage(&self) -> PathBuf {
        self.world().join("horizon-antidupe")
    }

    fn ledger(&self) -> Arc<dyn Sink> {
        self.configured(ENABLED)
    }

    fn configured(&self, config: &str) -> Arc<dyn Sink> {
        match load_from_server_toml(config, &self.world()) {
            Loaded::Active(ledger) => ledger,
            Loaded::Error(err) => panic!("{err}"),
            _ => panic!("expected active ledger"),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn drain(sink: &dyn Sink) -> Vec<Alert> {
    let mut alerts = Vec::new();
    sink.alerts(&mut alerts);
    alerts
}

fn slot(player: u128, slot: u16) -> Location {
    Location::PlayerSlot { player, slot }
}

fn totem(id: u64, at: Location) -> Held {
    Held {
        at,
        id: StackId::from_raw(id),
        item: "minecraft:totem_of_undying".into(),
        count: 1,
        max: 1,
        origin: Origin::Kept,
    }
}

fn at(held: &Held, loc: Location) -> Held {
    Held {
        at: loc,
        ..held.clone()
    }
}

fn view(sink: &dyn Sink, tick: u64, pass: Pass, player: u128, held: &[Held]) {
    sink.census(&Census {
        tick,
        pass,
        place: Place::Player(player),
        held,
    });
}

fn transaction<'a>(tick: u64, before: &'a [Held], after: &'a [Held]) -> Transaction<'a> {
    Transaction::new(tick, SURVIVAL, Cause::Click { menu: 2, mode: 0 })
        .closed(true)
        .before(before)
        .after(after)
}

fn assert_alert(sink: &dyn Sink, id: u64, expected: AlertKind) -> Alert {
    let alerts = drain(sink);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let alert = alerts.into_iter().next().unwrap();
    assert_eq!(
        std::mem::discriminant(&alert.kind),
        std::mem::discriminant(&expected)
    );
    assert_eq!(alert.id.raw(), id);
    alert
}

#[test]
fn config_validation_and_disabled_loader_do_not_touch_disk() {
    let scratch = Scratch::new();
    assert_eq!(
        parse_section("[server]\nport = 25565").unwrap(),
        Config::default()
    );
    for disabled in ["", "[antidupe]\nenabled = false"] {
        assert!(matches!(
            load_from_server_toml(disabled, &scratch.world()),
            Loaded::Disabled
        ));
    }
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
    for (section, message) in [
        ("mode = \"enforce\"", "use \"alert\""),
        ("instance = 4096", "0 to 4095"),
        ("unknown = true", "unknown field"),
        ("flush_ms = 0", "above zero"),
        ("log = \"../outside.log\"", "inside the server folder"),
    ] {
        let loaded = load_from_server_toml(
            &format!("[antidupe]\nenabled = true\n{section}"),
            &scratch.world(),
        );
        assert!(matches!(loaded, Loaded::Error(err) if err.contains(message)));
    }
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
}

#[test]
fn disabled_notifications_still_log_single_line_anomalies() {
    let scratch = Scratch::new();
    let Loaded::Active(sink) = load_from_server_toml(
        "[antidupe]\nenabled = true\nalerts = false\ntrack = \"all\"",
        &scratch.world(),
    ) else {
        panic!("enable ledger")
    };
    assert!(sink.policy().track_stackables);
    let item = Held {
        count: 2,
        item: "malformed\nname".into(),
        ..totem(0, slot(1, 0))
    };
    view(&*sink, 1, Pass::Load, 1, &[item]);
    assert!(drain(&*sink).is_empty());
    let log = fs::read_to_string(scratch.0.join("logs/antidupe.log")).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains("CountInflation"));
}

#[test]
fn resurrected_terminal_and_compacted_ids_alert() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let item = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &item);
    assert_eq!(
        ledger.transaction(&transaction(2, &item, &[])),
        Verdict::Allow
    );
    view(&*ledger, 3, Pass::Load, 1, &item);
    assert!(
        assert_alert(&*ledger, id, AlertKind::Resurrection)
            .detail
            .contains("terminal")
    );
    ledger.flush(Flush::Shutdown);
    drop(ledger);

    let ledger = scratch.ledger();
    view(&*ledger, 4, Pass::Load, 1, &item);
    let alert = assert_alert(&*ledger, id, AlertKind::Resurrection);
    assert!(alert.detail.contains("unknown"));
    assert!(!alert.post_crash);
}

#[test]
fn destruction_can_be_the_first_observation_of_a_reserved_stack() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let item = [totem(id, slot(1, 0))];
    let t = transaction(1, &item, &[]).closed(false).destroyed(&item);
    assert_eq!(ledger.transaction(&t), Verdict::Allow);
    view(&*ledger, 2, Pass::Load, 1, &item);
    assert!(
        assert_alert(&*ledger, id, AlertKind::Resurrection)
            .detail
            .contains("terminal")
    );
}

#[test]
fn stale_place_reload_resurrects_id_that_left_before_save() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    let moved = [at(&original[0], slot(2, 0))];
    view(&*ledger, 1, Pass::Load, 1, &original);
    assert_eq!(
        ledger.transaction(&transaction(2, &original, &moved)),
        Verdict::Allow
    );
    view(&*ledger, 3, Pass::Save, 1, &[]);
    view(&*ledger, 4, Pass::Unload, 1, &[]);
    ledger.flush(Flush::Shutdown);
    drop(ledger);

    let ledger = scratch.ledger();
    view(&*ledger, 5, Pass::Load, 1, &original);
    assert_alert(&*ledger, id, AlertKind::Resurrection);
}

#[test]
fn collision_within_view_is_immediate_and_idempotent() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &original);
    let both = [original[0].clone(), at(&original[0], slot(1, 1))];
    let t = transaction(2, &original, &both).closed(false);
    assert_eq!(ledger.transaction(&t), Verdict::Flag);
    assert_alert(&*ledger, id, AlertKind::LocationCollision);
    assert_eq!(ledger.transaction(&t), Verdict::Allow);
    assert!(drain(&*ledger).is_empty());

    view(&*ledger, 3, Pass::Load, 1, &both);
    assert_alert(&*ledger, id, AlertKind::LocationCollision);
    view(&*ledger, 3, Pass::Load, 1, &both);
    assert!(drain(&*ledger).is_empty());
}

#[test]
fn saved_home_is_an_immediate_cross_place_collision() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Save, 1, &original);
    view(&*ledger, 2, Pass::Unload, 1, &[]);
    view(&*ledger, 3, Pass::Load, 2, &[at(&original[0], slot(2, 0))]);
    assert_alert(&*ledger, id, AlertKind::LocationCollision);
}

#[test]
fn loaded_home_resolves_pending_on_its_next_census() {
    for confirm in [false, true] {
        let scratch = Scratch::new();
        let ledger = scratch.ledger();
        let id = ledger.reserve(1).start;
        let original = [totem(id, slot(1, 0))];
        let moved = [at(&original[0], slot(2, 0))];
        view(&*ledger, 1, Pass::Save, 1, &original);
        view(&*ledger, 2, Pass::Load, 1, &original);
        view(&*ledger, 3, Pass::Load, 2, &moved);
        view(&*ledger, 3, Pass::Load, 2, &moved);
        assert!(drain(&*ledger).is_empty());
        let home = if confirm { &original[..] } else { &[] };
        view(&*ledger, 4, Pass::Load, 1, home);
        if confirm {
            assert_alert(&*ledger, id, AlertKind::LocationCollision);
        } else {
            view(&*ledger, 5, Pass::Save, 2, &moved);
            view(&*ledger, 5, Pass::Unload, 2, &moved);
            assert!(drain(&*ledger).is_empty());
            view(&*ledger, 6, Pass::Load, 3, &[at(&original[0], slot(3, 0))]);
            let alert = assert_alert(&*ledger, id, AlertKind::LocationCollision);
            assert!(alert.detail.contains("PlayerSlot(2, 0)"));
        }
    }
}

#[test]
fn intentional_copy_uses_fresh_id_and_survival_copy_alerts() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &original);
    for (tick, actor) in [
        SURVIVAL,
        CREATIVE,
        Actor::Server,
        Actor::Command { by: Some(1) },
    ]
    .into_iter()
    .enumerate()
    {
        let tick = tick as u64 + 2;
        let child = ledger.reserve(1).start;
        let after = [
            original[0].clone(),
            Held {
                origin: Origin::CopyOf(original[0].id),
                ..totem(child, slot(1, tick as u16))
            },
        ];
        let t = {
            let mut t = transaction(tick, &original, &after).closed(false);
            t.actor = actor;
            t
        };
        if matches!(
            actor,
            Actor::Player {
                creative: false,
                ..
            }
        ) {
            assert_eq!(ledger.transaction(&t), Verdict::Flag);
            assert_alert(&*ledger, id, AlertKind::LocationCollision);
        } else {
            assert_eq!(ledger.transaction(&t), Verdict::Allow);
        }
        assert_eq!(ledger.transaction(&t), Verdict::Allow);
    }
    assert!(drain(&*ledger).is_empty());
    ledger.flush(Flush::Shutdown);
    drop(ledger);
    let (state, _, _, _) = wal::open(&scratch.storage(), 0, Duration::from_secs(1)).unwrap();
    assert_eq!(state.active.len(), 5);
    assert_eq!(
        state
            .active
            .values()
            .filter(|entry| entry.parent == id)
            .count(),
        4
    );
}

#[test]
fn overstack_and_closed_count_inflation_include_untracked_items() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    assert!(!ledger.policy().track_stackables);
    let overstacked = Held {
        count: 2,
        ..totem(0, slot(1, 0))
    };
    view(
        &*ledger,
        1,
        Pass::Load,
        1,
        std::slice::from_ref(&overstacked),
    );
    assert_alert(&*ledger, 0, AlertKind::CountInflation);
    assert_eq!(
        ledger.transaction(&transaction(2, &[], &[overstacked]).closed(false)),
        Verdict::Flag
    );
    assert_alert(&*ledger, 0, AlertKind::CountInflation);

    let before = [Held {
        item: "minecraft:diamond".into(),
        count: 10,
        max: 64,
        ..totem(0, slot(1, 0))
    }];
    let after = [
        Held {
            count: 7,
            ..before[0].clone()
        },
        Held {
            count: 5,
            ..at(&before[0], slot(1, 1))
        },
    ];
    let t = transaction(3, &before, &after);
    assert_eq!(ledger.transaction(&t), Verdict::Flag);
    let alert = assert_alert(&*ledger, 0, AlertKind::CountInflation);
    assert_eq!(&*alert.item, "minecraft:diamond");
    assert_eq!(ledger.transaction(&t), Verdict::Allow);
    assert_eq!(
        ledger.transaction(&{
            let mut t = t;
            t.tick = 4;
            t.actor = CREATIVE;
            t
        }),
        Verdict::Allow
    );
    assert!(drain(&*ledger).is_empty());
}

#[test]
fn nested_locations_hash_the_raw_parent_id() {
    let id = |seq| Location::Nested {
        within: StackId::new(0, seq),
        index: 0,
    };
    let keys: HashSet<_> = [id(1), id(2)].map(LocationKey::from_location).into();
    assert_eq!(keys.len(), 2);
}

#[test]
fn clean_lifecycle_moves_through_save_unload_drop_and_pickup() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let minted = [Held {
        origin: Origin::Fresh,
        ..totem(id, slot(1, 0))
    }];
    let moved = [totem(id, slot(1, 1))];
    assert_eq!(
        ledger.transaction(&{
            let mut t = transaction(1, &[], &minted);
            t.actor = Actor::Server;
            t
        }),
        Verdict::Allow
    );
    assert_eq!(
        ledger.transaction(&transaction(2, &minted, &moved)),
        Verdict::Allow
    );
    view(&*ledger, 3, Pass::Save, 1, &moved);
    ledger.flush(Flush::Save);
    view(&*ledger, 4, Pass::Unload, 1, &moved);
    view(&*ledger, 5, Pass::Load, 1, &moved);

    let drop = [at(&moved[0], Location::Entity { uuid: 99, slot: 0 })];
    assert_eq!(
        ledger.transaction(&{
            let mut t = transaction(6, &moved, &drop);
            t.cause = Cause::Drop;
            t
        }),
        Verdict::Allow
    );
    ledger.census(&Census {
        tick: 7,
        pass: Pass::Save,
        place: Place::EntityChunk {
            dim: 0,
            cx: 0,
            cz: 0,
        },
        held: &drop,
    });
    assert_eq!(
        ledger.transaction(&{
            let mut t = transaction(8, &drop, &moved);
            t.cause = Cause::Pickup;
            t
        }),
        Verdict::Allow
    );
    view(&*ledger, 9, Pass::Save, 1, &moved);
    view(&*ledger, 9, Pass::Save, 1, &moved);
    assert!(drain(&*ledger).is_empty());
}

fn entry(slot: u16) -> ActiveEntry {
    ActiveEntry {
        item: "minecraft:totem_of_undying".into(),
        count: 1,
        home: LocationKey::PlayerSlot(1, slot),
        place: PlaceKey::Player(1),
        parent: 0,
        missing_since_tick: None,
    }
}

#[test]
fn snapshot_and_wal_replay_restore_live_state_high_water_and_seals() {
    let scratch = Scratch::new();
    let dir = scratch.storage();
    let period = Duration::from_secs(1);
    let (mut state, mut allocator, mut writer, post_crash) = wal::open(&dir, 0, period).unwrap();
    assert!(!post_crash);
    let id = allocator.reserve(3).unwrap().start;
    state.set_active(id, entry(0));
    state.set_active(id + 1, entry(1));
    let seal = RecordKind::Seal {
        place: PlaceKey::Player(1),
        ids: [id, id + 1].into(),
        watched: None,
        vehicles: Default::default(),
    };
    state.apply(1, &seal);
    writer.checkpoint(&state, false).unwrap();
    writer
        .append(
            2,
            vec![
                RecordKind::Move {
                    id,
                    entry: entry(2),
                },
                RecordKind::Retire { id: id + 1 },
                RecordKind::Move {
                    id: id + 2,
                    entry: entry(3),
                },
            ],
        )
        .unwrap();
    drop(writer);
    drop(allocator);

    let (replayed, _, _, post_crash) = wal::open(&dir, 0, period).unwrap();
    assert!(post_crash);
    assert_eq!(replayed.active.len(), 2);
    assert_eq!(replayed.active[&id].home, LocationKey::PlayerSlot(1, 2));
    assert_eq!(
        replayed.active[&(id + 2)].home,
        LocationKey::PlayerSlot(1, 3)
    );
    assert_eq!(replayed.high_water_seq, id + 2);
    let sealed = &replayed.sealed_places[&PlaceKey::Player(1)];
    assert!(sealed.sealed);
    assert_eq!(sealed.ids, [id, id + 1].into());
}

#[test]
fn a_conflicting_load_after_restart_alerts_against_an_autosaved_holder() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Save, 1, &original);
    assert!(drain(&*ledger).is_empty());
    ledger.flush(Flush::Shutdown);
    drop(ledger);

    let reopened = scratch.ledger();
    assert!(drain(&*reopened).is_empty());
    view(&*reopened, 2, Pass::Load, 2, &[totem(id, slot(2, 0))]);
    assert_alert(&*reopened, id, AlertKind::LocationCollision);
}

#[test]
fn reopen_recovers_torn_tail_and_crc_damage_and_tags_alerts() {
    for corrupt_crc in [false, true] {
        let scratch = Scratch::new();
        let dir = scratch.storage();
        let (mut state, mut allocator, mut writer, _) =
            wal::open(&dir, 0, Duration::from_secs(1)).unwrap();
        let id = allocator.reserve(2).unwrap().start;
        state.set_active(id, entry(0));
        writer.checkpoint(&state, false).unwrap();
        writer
            .append(2, vec![RecordKind::Retire { id: id + 1 }])
            .unwrap();
        writer
            .append(
                3,
                vec![
                    RecordKind::Consume { id },
                    RecordKind::Move {
                        id: id + 1,
                        entry: entry(1),
                    },
                ],
            )
            .unwrap();
        drop(writer);
        // Isolate recovery of the tail from detection of an unclean allocator shutdown.
        allocator.clean_shutdown().unwrap();
        drop(allocator);

        let path = dir.join("wal.log");
        let mut bytes = fs::read(&path).unwrap();
        let mut from = 0;
        let mut starts = Vec::new();
        while from < bytes.len() {
            starts.push(from);
            let len = u32::from_le_bytes(bytes[from + 1..from + 5].try_into().unwrap()) as usize;
            from += len + 9;
        }
        assert_eq!(starts.len(), 3);
        let good_len = starts[2];
        if corrupt_crc {
            *bytes.last_mut().unwrap() ^= 1;
        } else {
            bytes.truncate(bytes.len() - 2);
        }
        fs::write(&path, bytes).unwrap();
        let ledger = scratch.ledger();
        assert_eq!(fs::metadata(&path).unwrap().len(), good_len as u64);
        view(&*ledger, 4, Pass::Load, 1, &[totem(id, slot(1, 0))]);
        assert!(
            drain(&*ledger).is_empty(),
            "the batch's first record was not applied"
        );
        view(&*ledger, 4, Pass::Load, 1, &[totem(id + 1, slot(1, 1))]);
        assert!(assert_alert(&*ledger, id + 1, AlertKind::Resurrection).post_crash);
        assert!(standing(&*ledger).is_empty());
    }
}

#[test]
fn reserved_ids_never_repeat_after_unclean_reopen() {
    let scratch = Scratch::new();
    let dir = scratch.storage();
    let period = Duration::from_secs(1);
    let (_, mut allocator, writer, _) = wal::open(&dir, 19, period).unwrap();
    let first = allocator.reserve(7).unwrap();
    assert_eq!(first, StackId::new(19, 1).raw()..StackId::new(19, 8).raw());
    assert!(wal::open(&dir, 19, period).is_err());
    drop(writer);
    drop(allocator);

    let (_, mut allocator, _writer, post_crash) = wal::open(&dir, 19, period).unwrap();
    let second = allocator.reserve(7).unwrap();
    assert!(post_crash);
    assert_eq!(second.start, StackId::new(19, 4097).raw());
    assert!(second.start > first.end);
}

#[test]
fn snapshot_rename_before_wal_truncate_does_not_replay_old_records() {
    let scratch = Scratch::new();
    let dir = scratch.storage();
    let period = Duration::from_secs(1);
    let (_, mut allocator, writer, _) = wal::open(&dir, 0, period).unwrap();
    let id = allocator.reserve(1).unwrap().start;
    writer
        .append(
            1,
            vec![
                RecordKind::Move {
                    id,
                    entry: entry(0),
                },
                RecordKind::Consume { id },
            ],
        )
        .unwrap();
    drop(writer);
    drop(allocator);

    let path = dir.join("wal.log");
    let old_wal = fs::read(&path).unwrap();
    let (state, allocator, mut writer, _) = wal::open(&dir, 0, period).unwrap();
    writer.checkpoint(&state, false).unwrap();
    drop(writer);
    drop(allocator);
    // Simulate power loss after the snapshot rename, before either the
    // history hard-link or the WAL replacement was made durable.
    fs::remove_file(dir.join("history/0.wal")).unwrap();
    fs::remove_file(dir.join("history/0.idx")).unwrap();
    fs::write(path, &old_wal).unwrap();

    let ledger = scratch.ledger();
    assert_eq!(fs::read(dir.join("history/0.wal")).unwrap(), old_wal);
    view(&*ledger, 2, Pass::Load, 1, &[totem(id, slot(1, 0))]);
    let alert = assert_alert(&*ledger, id, AlertKind::Resurrection);
    assert!(
        alert.detail.contains("unknown"),
        "old WAL must be skipped: {alert:?}"
    );
}

#[test]
#[ignore = "manual latency measurement"]
fn chest_transaction_latency() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let before: Vec<_> = ledger
        .reserve(54)
        .zip(0..54)
        .map(|(id, slot)| {
            totem(
                id,
                Location::Block {
                    dim: 0,
                    pos: [0, 64, 0],
                    slot,
                },
            )
        })
        .collect();
    let mut after = before.clone();
    after[0].id = before[1].id;
    after[1].id = before[0].id;
    ledger.census(&Census {
        tick: 0,
        pass: Pass::Load,
        place: Place::Chunk {
            dim: 0,
            cx: 0,
            cz: 0,
        },
        held: &before,
    });
    let mut samples = Vec::with_capacity(20_000);
    for tick in 1..=21_000 {
        let (a, b) = if tick % 2 == 1 {
            (&before, &after)
        } else {
            (&after, &before)
        };
        let t = transaction(tick, a, b);
        let start = Instant::now();
        let verdict = std::hint::black_box(ledger.transaction(&t));
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(verdict, Verdict::Allow);
        if tick > 1000 {
            samples.push(elapsed);
        }
    }
    assert!(drain(&*ledger).is_empty());
    samples.sort_unstable();
    let percentile = |p| samples[samples.len() * p / 100];
    println!(
        "54 tracked chest slots, 20,000 swaps (ns) median={} p95={} p99={}",
        percentile(50),
        percentile(95),
        percentile(99)
    );
}

#[test]
fn autosaved_resident_homes_reconcile_clean_departures_and_discard_old_candidates() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    let candidate = [at(&original[0], slot(2, 0))];
    let taken = [at(&original[0], slot(3, 0))];
    view(&*ledger, 1, Pass::Save, 1, &original);
    view(&*ledger, 2, Pass::Load, 2, &candidate);
    assert!(drain(&*ledger).is_empty());
    view(&*ledger, 3, Pass::Save, 2, &[]);
    view(&*ledger, 4, Pass::Save, 1, &original);
    assert!(
        drain(&*ledger).is_empty(),
        "a departed candidate cannot collide later"
    );
    view(&*ledger, 5, Pass::Load, 2, &candidate);
    assert_eq!(
        ledger.transaction(&transaction(6, &original, &taken)),
        Verdict::Allow
    );
    view(&*ledger, 7, Pass::Save, 3, &taken);
    assert!(
        drain(&*ledger).is_empty(),
        "a proven departure must clear past sightings"
    );

    // A second unobserved move remains pending while the authoritative holder is loaded.
    let fourth = [at(&original[0], slot(4, 0))];
    view(&*ledger, 8, Pass::Load, 4, &fourth);
    view(&*ledger, 9, Pass::Save, 3, &[]);
    view(&*ledger, 10, Pass::Save, 4, &fourth);
    assert!(drain(&*ledger).is_empty());
}

#[test]
fn empty_manifest_entries_and_local_tombstones_compact_while_foreign_tombstones_survive() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let foreign = StackId::new(7, 89).raw();
    let original = [totem(foreign, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &original);
    view(&*ledger, 2, Pass::Save, 1, &original);
    assert_eq!(
        ledger.transaction(&transaction(3, &original, &[])),
        Verdict::Allow
    );
    for player in 1..100 {
        view(&*ledger, 4, Pass::Save, player, &[]);
    }
    ledger.flush(Flush::Shutdown);
    drop(ledger);
    let (state, allocator, writer, _) =
        wal::open(&scratch.storage(), 0, Duration::from_secs(1)).unwrap();
    assert!(state.sealed_places.is_empty());
    assert!(state.active.is_empty());
    assert!(state.terminal.contains_key(&foreign));
    drop(writer);
    drop(allocator);
    let ledger = scratch.ledger();
    view(&*ledger, 5, Pass::Load, 1, &original);
    assert_alert(&*ledger, foreign, AlertKind::Resurrection);
}

#[test]
fn checkpoint_reports_failure_once_and_recovers_authoritative_state_and_wal() {
    let scratch = Scratch::new();
    let ledger = scratch.configured(&format!("{ENABLED}\ncheckpoint_mb = 0"));
    let id = ledger.reserve(3).start;
    let block_wal = scratch.storage().join("wal.log.tmp");
    fs::create_dir(&block_wal).unwrap();
    let original = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &original);
    ledger.flush(Flush::Save);
    // The next save barrier observes the failed background rotation.
    ledger.flush(Flush::Save);
    let mut alerts = drain(&*ledger);
    assert_eq!(alerts.len(), 1);
    assert!(matches!(
        alerts.pop().unwrap().kind,
        AlertKind::StorageDegraded
    ));
    ledger.flush(Flush::Save);
    assert!(drain(&*ledger).is_empty());
    // This observation occurs while the writer is degraded.
    let moved = [at(&original[0], slot(2, 0))];
    assert_eq!(
        ledger.transaction(&transaction(2, &original, &moved)),
        Verdict::Allow
    );
    fs::remove_dir(&block_wal).unwrap();
    ledger.flush(Flush::Save);
    assert!(drain(&*ledger).is_empty());
    view(&*ledger, 3, Pass::Load, 2, &[totem(id + 1, slot(2, 1))]);
    ledger.flush(Flush::Shutdown);
    drop(ledger);

    let (state, _, _, post_crash) =
        wal::open(&scratch.storage(), 0, Duration::from_secs(1)).unwrap();
    assert!(!post_crash);
    assert_eq!(state.active[&id].home, LocationKey::PlayerSlot(2, 0));
    assert_eq!(state.active[&(id + 1)].home, LocationKey::PlayerSlot(2, 1));
}

#[test]
fn torn_multi_record_batch_replays_none_of_its_records() {
    let scratch = Scratch::new();
    let dir = scratch.storage();
    let period = Duration::from_secs(1);
    let (_, mut allocator, writer, _) = wal::open(&dir, 0, period).unwrap();
    let ids = allocator.reserve(2).unwrap();
    writer
        .append(
            7,
            ids.map(|id| RecordKind::Move {
                id,
                entry: entry(id as u16),
            })
            .collect(),
        )
        .unwrap();
    drop(writer);
    drop(allocator);

    let path = dir.join("wal.log");
    let full = fs::read(&path).unwrap();
    assert!(full.len() > 50);
    fs::write(path, &full[..full.len() - 1]).unwrap();
    let (state, _, _, post_crash) = wal::open(&dir, 0, period).unwrap();
    assert!(post_crash);
    assert!(state.active.is_empty());
    assert_eq!(state.high_water_seq, 0);
}

#[test]
fn a_turn_that_loses_a_stack_keeps_the_id_live_for_a_later_transfer() {
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let held = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &held);
    assert_eq!(
        ledger.transaction(&Transaction::new(2, SURVIVAL, Cause::Tick)),
        Verdict::Allow
    );
    let entity = [at(&held[0], Location::Entity { uuid: 7, slot: 0 })];
    // With a missing home this commits a move immediately. A second sight
    // while the entity is sealed proves that the earlier move was accepted.
    let place = Place::EntityChunk {
        dim: 0,
        cx: 0,
        cz: 0,
    };
    ledger.census(&Census {
        tick: 3,
        pass: Pass::Save,
        place,
        held: &entity,
    });
    ledger.census(&Census {
        tick: 4,
        pass: Pass::Unload,
        place,
        held: &entity,
    });
    assert!(drain(&*ledger).is_empty());
    view(&*ledger, 5, Pass::Load, 1, &held);
    assert!(
        assert_alert(&*ledger, id, AlertKind::Resurrection)
            .detail
            .contains("after a save")
    );
}

#[test]
fn destroying_a_container_keeps_spilled_children_alive_and_flags_a_stale_shell() {
    use horizon_core::provenance::Destroy;
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(2).start;
    let ground = Location::Entity { uuid: 10, slot: 0 };
    let shell = Held {
        item: "minecraft:shulker_box".into(),
        ..totem(id, ground)
    };
    let child = totem(
        id + 1,
        Location::Nested {
            within: shell.id,
            index: 2,
        },
    );
    let before = [shell.clone(), child.clone()];
    let after = [at(&child, Location::Entity { uuid: 11, slot: 0 })];
    let place = Place::EntityChunk {
        dim: 1,
        cx: 0,
        cz: 0,
    };
    ledger.census(&Census {
        tick: 1,
        pass: Pass::Load,
        place,
        held: &before,
    });
    assert_eq!(
        ledger.transaction(
            &Transaction::new(2, Actor::Server, Cause::Destroy(Destroy::Burn))
                .before(&before)
                .after(&after)
                .destroyed(&before)
        ),
        Verdict::Allow
    );
    ledger.census(&Census {
        tick: 3,
        pass: Pass::Save,
        place,
        held: &after,
    });
    assert!(drain(&*ledger).is_empty());
    ledger.census(&Census {
        tick: 4,
        pass: Pass::Load,
        place,
        held: &[shell],
    });
    assert!(
        assert_alert(&*ledger, id, AlertKind::Resurrection)
            .detail
            .contains("terminal")
    );
}

fn diamond(count: u32, at: Location) -> Held {
    Held {
        at,
        id: StackId::NONE,
        item: "minecraft:diamond".into(),
        count,
        max: 64,
        origin: Origin::Kept,
    }
}

#[test]
fn valuables_seal_count_only_changes_and_persist_across_checkpoints() {
    let scratch = Scratch::new();
    let config = Config {
        enabled: true,
        track: Track::Valuables,
        log: String::new(),
        ..Config::default()
    };
    let open = || crate::ledger::Ledger::open(config.clone(), &scratch.world()).unwrap();
    let place = Place::Chunk {
        dim: 3,
        cx: 0,
        cz: 0,
    };
    let slot = |slot| Location::Block {
        dim: 3,
        pos: [0, 65, 0],
        slot,
    };
    let census = |sink: &dyn Sink, tick, pass, held: &[Held]| {
        sink.census(&Census {
            tick,
            pass,
            place,
            held,
        })
    };
    {
        let ledger = open();
        assert!(!ledger.policy().track_stackables);
        assert!(
            ledger
                .policy()
                .watched
                .iter()
                .any(|item| &**item == "minecraft:diamond")
        );
        census(&ledger, 1, Pass::Save, &[diamond(10, slot(0))]);
        ledger.flush(Flush::Save);
        let split = [diamond(3, slot(0)), diamond(5, slot(1))];
        let on_player = [diamond(2, Location::PlayerSlot { player: 1, slot: 0 })];
        let after = [split[0].clone(), split[1].clone(), on_player[0].clone()];
        assert_eq!(
            ledger.transaction(&transaction(2, &[diamond(10, slot(0))], &after)),
            Verdict::Allow
        );
        // Only the watched counts change, with an unchanged (empty) ID set.
        census(&ledger, 2, Pass::Save, &split);
        ledger.flush(Flush::Periodic);
        assert!(drain(&ledger).is_empty());
    }
    {
        let ledger = open();
        census(&ledger, 3, Pass::Load, &[diamond(8, slot(0))]);
        assert!(drain(&ledger).is_empty());
        census(&ledger, 4, Pass::Unload, &[diamond(8, slot(0))]);
        census(&ledger, 5, Pass::Load, &[diamond(9, slot(0))]);
        assert_alert(&ledger, 0, AlertKind::CountInflation);
        ledger.flush(Flush::Shutdown);
    }
    let ledger = open();
    census(&ledger, 6, Pass::Load, &[diamond(9, slot(0))]);
    let alert = assert_alert(&ledger, 0, AlertKind::CountInflation);
    assert!(!alert.post_crash);
}

#[test]
fn valuables_allow_only_the_watched_cargo_returning_from_a_saved_player_vehicle() {
    let scratch = Scratch::new();
    let ledger = crate::ledger::Ledger::open(
        Config {
            enabled: true,
            track: Track::Valuables,
            log: String::new(),
            ..Config::default()
        },
        &scratch.world(),
    )
    .unwrap();
    let place = Place::EntityChunk {
        dim: 3,
        cx: 1,
        cz: 2,
    };
    let cargo = Location::Entity { uuid: 51, slot: 0 };
    ledger.census(&Census {
        tick: 1,
        pass: Pass::Save,
        place,
        held: &[],
    });
    ledger.census(&Census {
        tick: 2,
        pass: Pass::Unload,
        place,
        held: &[],
    });
    view(&ledger, 2, Pass::Save, 1, &[diamond(6, cargo)]);
    view(&ledger, 2, Pass::Unload, 1, &[diamond(6, cargo)]);
    view(&ledger, 3, Pass::Load, 1, &[diamond(6, cargo)]);
    let imported = [diamond(6, cargo)];
    let restored = |tick, held| Census {
        tick,
        pass: Pass::Load,
        place,
        held,
    };
    ledger.census_vehicle_restore(&restored(4, &imported), 1, &imported);
    assert!(drain(&ledger).is_empty());

    ledger.census(&Census {
        tick: 5,
        pass: Pass::Unload,
        place,
        held: &[],
    });
    let inflated = [diamond(7, cargo)];
    ledger.census_vehicle_restore(&restored(6, &inflated), 1, &imported);
    assert_alert(&ledger, 0, AlertKind::CountInflation);

    ledger.census(&Census {
        tick: 6,
        pass: Pass::Unload,
        place,
        held: &[],
    });
    let other = [diamond(6, Location::Entity { uuid: 52, slot: 0 })];
    ledger.census_vehicle_restore(&restored(8, &other), 1, &imported);
    assert_alert(&ledger, 0, AlertKind::CountInflation);

    ledger.census(&Census {
        tick: 7,
        pass: Pass::Unload,
        place,
        held: &[],
    });
    ledger.census_vehicle_restore(&restored(10, &imported), 2, &imported);
    assert_alert(&ledger, 0, AlertKind::CountInflation);
}

#[test]
fn watched_only_seal_replays_after_a_phase_one_wal_batch() {
    let scratch = Scratch::new();
    let dir = scratch.storage();
    let period = Duration::from_secs(1);
    let (mut state, allocator, writer, _) = wal::open(&dir, 0, period).unwrap();
    let place = PlaceKey::Chunk(1, 0, 0);
    let legacy = RecordKind::Seal {
        place: place.clone(),
        ids: HashSet::new(),
        watched: None,
        vehicles: Default::default(),
    };
    state.apply(1, &legacy);
    let watched = [("minecraft:diamond".into(), 6u64)].into();
    let updated = RecordKind::Seal {
        place: place.clone(),
        ids: HashSet::new(),
        watched: Some(watched),
        vehicles: Default::default(),
    };
    writer.append(1, vec![legacy]).unwrap();
    writer.append(2, vec![updated]).unwrap();
    drop(writer);
    drop(allocator);
    let (replayed, _, _, _) = wal::open(&dir, 0, period).unwrap();
    let saved = &replayed.sealed_places[&place];
    assert!(saved.sealed && saved.ids.is_empty());
    assert_eq!(saved.watched.as_ref().unwrap()["minecraft:diamond"], 6);
}

#[test]
fn a_bucket_transformation_with_the_same_id_keeps_its_lineage() {
    use horizon_core::provenance::Destroy;
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let full = Held {
        item: "minecraft:water_bucket".into(),
        ..totem(id, slot(1, 0))
    };
    let empty = Held {
        item: "minecraft:bucket".into(),
        max: 16,
        ..full.clone()
    };
    let before = [full];
    let after = [empty];
    view(&*ledger, 1, Pass::Load, 1, &before);
    assert_eq!(
        ledger.transaction(
            &Transaction::new(2, SURVIVAL, Cause::Destroy(Destroy::Used))
                .before(&before)
                .after(&after)
                .destroyed(&before),
        ),
        Verdict::Allow
    );
    view(&*ledger, 3, Pass::Load, 1, &after);
    assert!(drain(&*ledger).is_empty());
}

#[test]
fn a_mod_restore_of_a_terminal_id_is_a_resurrection() {
    use horizon_core::provenance::Destroy;
    let scratch = Scratch::new();
    let config = Config {
        enabled: true,
        ..Config::default()
    };
    let ledger = crate::ledger::Ledger::open(config.clone(), &scratch.world()).unwrap();
    let snapshot = [totem(ledger.reserve(1).start, slot(1, 0))];
    view(&ledger, 1, Pass::Load, 1, &snapshot);
    let consumed =
        Transaction::new(2, SURVIVAL, Cause::Destroy(Destroy::Used)).destroyed(&snapshot);
    assert_eq!(ledger.transaction(&consumed), Verdict::Allow);
    let restore = Transaction::new(3, Actor::Mod, Cause::ModWrite).after(&snapshot);
    assert_eq!(ledger.transaction(&restore), Verdict::Flag);
    assert_alert(&ledger, snapshot[0].id.raw(), AlertKind::Resurrection);
    assert!(standing(&ledger).is_empty());
    let log = fs::read_to_string(scratch.0.join(&config.log)).unwrap();
    assert!(
        log.contains("kind=Resurrection") && log.contains("actor=Some(Mod)"),
        "{log}"
    );
}

#[test]
fn expanding_watch_items_only_compares_previously_covered_items() {
    let scratch = Scratch::new();
    let open = |watched: &[&str]| {
        crate::ledger::Ledger::open(
            Config {
                enabled: true,
                track: Track::Valuables,
                log: String::new(),
                watched: watched.iter().map(|item| (*item).into()).collect(),
                ..Config::default()
            },
            &scratch.world(),
        )
        .unwrap()
    };
    let place = Place::Chunk {
        dim: 3,
        cx: 0,
        cz: 0,
    };
    let block = |slot| Location::Block {
        dim: 3,
        pos: [0, 65, 0],
        slot,
    };
    let unchanged = [
        diamond(4, block(0)),
        Held {
            item: "minecraft:emerald".into(),
            ..diamond(8, block(1))
        },
    ];
    let census = |ledger: &dyn Sink, tick, pass, held: &[Held]| {
        ledger.census(&Census {
            tick,
            pass,
            place,
            held,
        })
    };
    {
        let ledger = open(&["minecraft:diamond"]);
        census(&ledger, 1, Pass::Save, &unchanged);
    }
    let watched = [
        "minecraft:diamond",
        "minecraft:emerald",
        "minecraft:iron_ingot",
    ];
    {
        let ledger = open(&watched);
        census(&ledger, 2, Pass::Load, &unchanged);
        assert!(drain(&ledger).is_empty());
        census(&ledger, 3, Pass::Save, &unchanged);
    }
    let ledger = open(&watched);
    let mut changed = unchanged.to_vec();
    changed[1].count += 1;
    changed.push(Held {
        item: "minecraft:iron_ingot".into(),
        ..diamond(1, block(2))
    });
    census(&ledger, 4, Pass::Load, &changed);
    let mut items: Vec<_> = drain(&ledger)
        .into_iter()
        .map(|alert| {
            assert!(matches!(alert.kind, AlertKind::CountInflation));
            alert.item
        })
        .collect();
    items.sort();
    assert_eq!(
        items.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
        ["minecraft:emerald", "minecraft:iron_ingot"]
    );
}

#[test]
fn provenance_minted_sources_survive_wal_and_snapshot_before_first_sight() {
    use horizon_core::provenance::{MintSource, Minted, Query};
    let sources = [
        MintSource::BlockBreak,
        MintSource::MobDrop,
        MintSource::LootChest,
        MintSource::Fishing,
        MintSource::Craft,
        MintSource::Smelt,
        MintSource::Trade,
        MintSource::Command,
    ];
    for checkpoint in [false, true] {
        let scratch = Scratch::new();
        let dir = scratch.storage();
        let (mut state, mut ids, mut writer, _) =
            wal::open(&dir, 0, Duration::from_secs(60)).unwrap();
        let start = ids.reserve(sources.len() as u32).unwrap().start;
        for (index, source) in sources.into_iter().enumerate() {
            let id = start + index as u64;
            let record = RecordKind::Minted(Minted {
                tick: 2,
                id: StackId::from_raw(id),
                item: "minecraft:totem_of_undying".into(),
                count: 1,
                source,
                actor: SURVIVAL,
                at: slot(1, index as u16),
            });
            state.apply(2, &record);
            writer.append(2, vec![record]).unwrap();
        }
        if checkpoint {
            writer.checkpoint(&state, false).unwrap();
        }
        drop(writer);
        drop(ids);
        let ledger = scratch.ledger();
        assert!(ledger.query(0, &Query::Status).lines[0].contains("unsighted minted=8"));
        for (index, source) in sources.into_iter().enumerate() {
            let id = start + index as u64;
            let held = [totem(id, slot(1, index as u16))];
            assert_eq!(
                ledger.transaction(&transaction(3, &held, &held)),
                Verdict::Allow
            );
            let report = ledger.query(index as u64, &Query::Trace(held[0].id));
            assert!(
                report.lines[0].contains(&format!("mint_source=Some({source:?})")),
                "{report:?}"
            );
        }
        assert!(drain(&*ledger).is_empty());
        assert!(ledger.query(0, &Query::Status).lines[0].contains("unsighted minted=0"));
    }
}

#[test]
fn provenance_velocity_alerts_are_advisory_and_visible_in_queries() {
    use horizon_core::provenance::{MintSource, Minted, Query};
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let mut mint = Minted {
        tick: 1,
        id: StackId::NONE,
        item: "minecraft:rail".into(),
        count: 513,
        source: MintSource::BlockBreak,
        actor: Actor::Server,
        at: Location::Block {
            dim: 0,
            pos: [-1, 64, 16],
            slot: 0,
        },
    };
    ledger.minted(&mint);
    ledger.minted(&mint);
    mint.item = "minecraft:diamond".into();
    mint.count = 257;
    mint.actor = SURVIVAL;
    mint.source = MintSource::MobDrop;
    ledger.minted(&mint);
    let alerts = drain(&*ledger);
    assert_eq!(alerts.len(), 2);
    assert!(alerts.iter().all(|a| matches!(a.kind, AlertKind::Velocity)));
    assert!(alerts[0].detail.contains("Chunk(0, -1, 1)"));
    assert!(alerts[1].detail.contains("Player(1)"));
    assert!(ledger.query(0, &Query::Alerts { limit: 1 }).lines[0].contains("Player(1)"));
    assert!(
        ledger
            .query(0, &Query::Status)
            .lines
            .iter()
            .any(|line| line.contains("Velocity=2"))
    );
    assert_eq!(
        ledger.transaction(&transaction(1, &[], &[])),
        Verdict::Allow
    );
}

#[test]
fn provenance_save_barrier_does_not_create_a_below_threshold_snapshot() {
    use horizon_core::provenance::{MintSource, Minted};
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let dir = scratch.storage();
    let marker_len = fs::metadata(dir.join("wal.log")).unwrap().len();
    ledger.minted(&Minted {
        tick: 1,
        id: StackId::NONE,
        count: 1,
        item: "minecraft:diamond".into(),
        source: MintSource::Fishing,
        actor: SURVIVAL,
        at: slot(1, 0),
    });
    ledger.flush(Flush::Save);
    assert!(fs::metadata(dir.join("wal.log")).unwrap().len() > marker_len);
    assert!(!dir.join("snapshot.bin").exists());
    assert!(!dir.join("history").exists());
    ledger.flush(Flush::Shutdown);
    assert!(dir.join("snapshot.bin").is_file());
    assert!(dir.join("history/0.idx").is_file());
}

#[test]
fn provenance_history_trace_follows_rotated_parents_and_children() {
    use horizon_core::provenance::{MintSource, Query};
    let scratch = Scratch::new();
    let dir = scratch.storage();
    let mut parent = 0;
    let mut chain = Vec::new();
    for tick in 1..=4 {
        let (mut state, mut ids, mut writer, _) =
            wal::open(&dir, 0, Duration::from_secs(60)).unwrap();
        let id = ids.reserve(1).unwrap().start;
        let record = RecordKind::Split {
            id,
            entry: ActiveEntry {
                parent,
                ..entry(tick as u16)
            },
            source: MintSource::Copy,
            actor: Some(SURVIVAL),
        };
        state.apply(tick, &record);
        writer.append(tick, vec![record]).unwrap();
        writer.save(&mut state, true).unwrap();
        chain.push(id);
        parent = id;
    }
    let ledger = scratch.ledger();
    let ticket = 55;
    let trace = ledger.query(ticket, &Query::Trace(StackId::from_raw(chain[2])));
    assert!(!trace.done);
    assert!(trace.lines[0].contains("mint_source=Some(Copy)"));
    let started = Instant::now();
    let mut out = Vec::new();
    while out.is_empty() && started.elapsed() < Duration::from_secs(3) {
        std::thread::yield_now();
        ledger.reports(&mut out);
    }
    let (received, report) = out.pop().expect("async trace response");
    assert_eq!(received, ticket);
    assert!(report.done);
    for (index, generation) in [0, 1, 2].into_iter().enumerate() {
        assert!(
            report
                .lines
                .iter()
                .any(|line| line
                    .starts_with(&format!("history {generation} #{:#018x}", chain[index]))),
            "{report:?}"
        );
    }
    assert_eq!(
        report.lines.last().unwrap(),
        &format!("children: {:#018x}", chain[3])
    );
}

#[test]
fn provenance_trace_reads_pending_consumption_from_the_active_wal() {
    use horizon_core::provenance::{Destroy, Query};

    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let mut stacks = [totem(id, slot(1, 0))];
    let _ = ledger.transaction(&Transaction::new(1, SURVIVAL, Cause::Pickup).after(&stacks));
    for tick in 2..=100 {
        let next = [totem(id, slot(1, tick as u16))];
        let _ = ledger.transaction(
            &Transaction::new(tick, SURVIVAL, Cause::Pickup)
                .before(&stacks)
                .after(&next),
        );
        stacks = next;
    }
    let _ = ledger.transaction(
        &Transaction::new(101, SURVIVAL, Cause::Destroy(Destroy::Used))
            .before(&stacks)
            .destroyed(&stacks),
    );
    // A query must capture both records without an operator save or rotation.
    let trace = ledger.query(17, &Query::Trace(stacks[0].id));
    assert!(!trace.done);
    assert!(trace.lines[0].contains("no live entry"));
    let started = Instant::now();
    let mut reports = Vec::new();
    while reports.is_empty() && started.elapsed() < Duration::from_secs(3) {
        ledger.reports(&mut reports);
        std::thread::yield_now();
    }
    let (ticket, report) = reports.pop().expect("active WAL report");
    assert_eq!(ticket, 17);
    assert!(
        report.done
            && report
                .lines
                .iter()
                .any(|line| line.starts_with("active ") && line.contains("Consume"))
    );
    assert_eq!(report.lines.last().unwrap(), "... truncated");
    assert!(!scratch.storage().join("snapshot.bin").exists());
}

fn standing(sink: &dyn Sink) -> Vec<(u64, bool)> {
    let mut changes = Vec::new();
    sink.standing(&mut changes);
    changes
        .into_iter()
        .map(|(id, held)| (id.raw(), held))
        .collect()
}

const QUARANTINE: &str = "[antidupe]\nenabled=true\nmode='quarantine'\nlog=''";

#[test]
fn alert_overlap_counts_only_a_confirmed_collision_and_never_persists_a_hold() {
    use horizon_core::provenance::Query;
    let scratch = Scratch::new();
    let ledger = scratch.ledger();
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 0))];
    view(&*ledger, 1, Pass::Load, 1, &original);
    view(&*ledger, 2, Pass::Load, 2, &[totem(id, slot(2, 0))]);
    assert!(
        ledger
            .query(0, &Query::Status)
            .lines
            .iter()
            .any(|s| s == "would quarantine 0")
    );
    view(&*ledger, 3, Pass::Load, 1, &original);
    assert_alert(&*ledger, id, AlertKind::LocationCollision);
    assert!(
        ledger
            .query(0, &Query::Status)
            .lines
            .iter()
            .any(|s| s == "would quarantine 1")
    );
    assert!(standing(&*ledger).is_empty());
    let refused = ledger.query_as(0, &Query::Quarantine(original[0].id), 4, Actor::Server);
    assert!(refused.lines[0].contains("disabled"));
    ledger.flush(Flush::Shutdown);
    drop(ledger);
    let ledger = scratch.configured(QUARANTINE);
    assert!(standing(&*ledger).is_empty());
}

#[test]
fn quarantine_release_is_visible_in_durable_wal_before_shutdown_and_has_an_audit_actor() {
    use horizon_core::provenance::Query;
    let scratch = Scratch::new();
    let recovered = Scratch::new();
    let ledger =
        scratch.configured("[antidupe]\nenabled=true\nmode='quarantine'\nlog=''\nflush_ms=60000");
    let id = StackId::from_raw(ledger.reserve(2).start);
    let actor = Actor::Command { by: Some(123) };
    let invalid = StackId::new(1, 0);
    view(
        &*ledger,
        1,
        Pass::Load,
        1,
        &[totem(invalid.raw(), slot(1, 1))],
    );
    assert!(
        ledger
            .query_as(0, &Query::Quarantine(invalid), 1, actor)
            .lines[0]
            .contains("not a valid issued ID")
    );
    let unissued = StackId::from_raw(id.raw() + 1);
    assert!(
        ledger
            .query_as(0, &Query::Quarantine(unissued), 1, actor)
            .lines[0]
            .contains("not a known issued ID")
    );
    view(&*ledger, 1, Pass::Load, 1, &[totem(id.raw(), slot(1, 0))]);
    assert!(ledger.query_as(0, &Query::Quarantine(id), 2, actor).lines[0].contains("held."));
    assert_eq!(standing(&*ledger), [(id.raw(), true)]);
    assert!(ledger.query_as(0, &Query::Release(id), 17, actor).lines[0].contains("released."));
    assert_eq!(standing(&*ledger), [(id.raw(), false)]);
    assert!(ledger.query_as(0, &Query::Release(id), 18, actor).lines[0].contains("not held."));
    std::fs::create_dir_all(recovered.storage()).unwrap();
    for name in ["wal.log", "id_state.bin"] {
        fs::copy(scratch.storage().join(name), recovered.storage().join(name)).unwrap();
    }
    wal::assert_audited_release(&recovered.storage(), id.raw(), 17);
    let after = recovered.configured(QUARANTINE);
    assert!(standing(&*after).is_empty());
}

#[test]
fn dirty_recovery_holds_the_same_id_once_both_holders_are_observed_live() {
    let scratch = Scratch::new();
    let recovery = Scratch::new();
    let ledger = scratch.configured(QUARANTINE);
    let id = ledger.reserve(1).start;
    let original = [totem(id, slot(1, 1))];
    let duplicate = [totem(id, slot(2, 2))];
    view(&*ledger, 1, Pass::Save, 1, &original);
    assert_eq!(
        ledger.transaction(&transaction(2, &[], &duplicate).closed(false)),
        Verdict::Allow
    );
    ledger.flush(Flush::Save);
    fs::create_dir_all(recovery.storage()).unwrap();
    for name in ["wal.log", "id_state.bin"] {
        fs::copy(scratch.storage().join(name), recovery.storage().join(name)).unwrap();
    }

    let ledger = recovery.configured(QUARANTINE);
    // A pre-crash candidate stays ambiguous, even if the original holder is now live.
    view(&*ledger, 3, Pass::Save, 1, &original);
    assert!(assert_alert(&*ledger, id, AlertKind::LocationCollision).post_crash);
    assert!(standing(&*ledger).is_empty());

    let overlap = transaction(4, &[], &duplicate).closed(false);
    assert_eq!(ledger.transaction(&overlap), Verdict::Allow);
    assert!(standing(&*ledger).is_empty());
    view(&*ledger, 5, Pass::Save, 1, &original);
    assert!(!assert_alert(&*ledger, id, AlertKind::LocationCollision).post_crash);
    assert_eq!(standing(&*ledger), [(id, true)]);
}

#[test]
fn mod_copy_policy_rekeys_with_mod_attribution_and_alerts_only_when_configured() {
    use horizon_core::provenance::Query;
    for (mode, expected) in [("allow", Verdict::Allow), ("alert", Verdict::Flag)] {
        let scratch = Scratch::new();
        let ledger = scratch.configured(&format!("{ENABLED}\nmod_copies='{mode}'"));
        let id = ledger.reserve(2).start;
        let original = totem(id, slot(1, 0));
        let copy = Held {
            origin: Origin::CopyOf(original.id),
            ..totem(id + 1, slot(1, 1))
        };
        view(&*ledger, 1, Pass::Load, 1, std::slice::from_ref(&original));
        let both = [original, copy];
        let t = Transaction::new(2, Actor::Mod, Cause::ModWrite).after(&both);
        assert_eq!(ledger.transaction(&t), expected);
        let report = ledger.query(1, &Query::Trace(both[1].id));
        assert!(
            report
                .lines
                .iter()
                .any(|s| s.contains("mint_source=Some(Mod)"))
        );
        assert!(standing(&*ledger).is_empty());
    }
}
