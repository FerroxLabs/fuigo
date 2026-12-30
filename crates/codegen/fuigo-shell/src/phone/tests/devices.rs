#![allow(
    clippy::disallowed_methods,
    reason = "mutations are limited to the test's temporary pairing store"
)]

use super::*;

fn device(id: &str, counter: u64, last_seen: u64) -> Device {
    Device {
        sub: Uuid::from_u128(42),
        device_id: id.to_owned(),
        name: "Phone".to_owned(),
        x25519_pub: [id.as_bytes()[0]; 32],
        pairing_counter: counter,
        paired_unix: 1,
        last_seen_unix: last_seen,
        push: None,
        confirmation: String::new(),
    }
}

fn host() -> super::super::keys::StaticKey {
    super::super::keys::StaticKey::from_bytes([7; 32])
}

fn id_of(row: &Device) -> [u8; 16] {
    super::super::keys::key_id(&row.x25519_pub)
}

/// Pair `rows` through the confirmed path at their own counters.
fn paired(home: &Path, rows: &[Device]) -> DeviceStore {
    let store = DeviceStore::new(home);
    for row in rows {
        let mut counters = PairingCounters::default();
        let _observation = counters.observe(row.sub, row.pairing_counter);
        let copy: Device = serde_json::from_value(serde_json::to_value(row).unwrap()).unwrap();
        store.pair_confirmed(copy, &counters, &host()).unwrap();
    }
    store
}

#[test]
fn pairing_writers_merge_under_the_stable_lock_and_revocation_reloads() {
    let home = tempfile::tempdir().unwrap();
    let mut readers = DeviceStore::new(home.path());
    let sub = device("a", 9, 0).sub;
    std::thread::scope(|scope| {
        for id in ["a", "b"] {
            let home = home.path();
            scope.spawn(move || {
                let mut counters = PairingCounters::default();
                assert_eq!(counters.observe(sub, 9), CounterObservation::Increased);
                DeviceStore::new(home)
                    .pair_confirmed(device(id, 9, 0), &counters, &host())
                    .unwrap();
            });
        }
    });
    assert_eq!(readers.devices().len(), 2);
    DeviceStore::new(home.path()).revoke(sub, "a").unwrap();
    assert_eq!(readers.devices().len(), 1);
    assert_eq!(readers.devices()[0].device_id, "b");
}

#[test]
fn expiry_fails_closed_for_corrupt_or_unreadable_replacement() {
    let home = tempfile::tempdir().unwrap();
    let mut devices = DeviceStore::new(home.path());
    devices
        .edit(|rows| {
            rows.extend([device("a", 1, 1), device("b", 1, 90_000)]);
            Ok(())
        })
        .unwrap();
    devices.prune(100_000, 1).unwrap();
    assert_eq!(devices.devices().len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = devices.root.join(DEVICES);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(devices.devices().is_empty());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    store::replace(&devices.root, DEVICES, |file| {
        use std::io::Write as _;
        file.write_all(b"invalid")
    })
    .unwrap();
    assert!(devices.devices().is_empty());
}

#[cfg(unix)]
#[test]
fn directory_and_contents_are_private_and_lock_symlinks_are_refused() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let home = tempfile::tempdir().unwrap();
    let store = DeviceStore::new(home.path());
    store.edit(|_| Ok(())).unwrap();
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&store.root), 0o700);
    assert_eq!(mode(&store.root.join(DEVICES)), 0o600);
    let lock = store.root.join(LOCK);
    assert_eq!(mode(&lock), 0o600);
    std::fs::remove_file(&lock).unwrap();
    symlink(store.root.join(DEVICES), lock).unwrap();
    assert!(store.edit(|_| Ok(())).is_err());
}

/// A setgid FUIGO_HOME makes a new folder 02700; the store created there is narrowed to 0700 and opens.
#[cfg(unix)]
#[test]
fn a_store_created_under_a_setgid_home_is_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o2755)).unwrap();
    let store = DeviceStore::new(home.path());
    store.edit(|_| Ok(())).unwrap();
    let mode = store.root.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o700);
}

#[test]
fn restart_seeds_high_water_mark_and_ignores_rollback() {
    let home = tempfile::tempdir().unwrap();
    let mut devices = DeviceStore::new(home.path());
    let sub = device("b", 7, 0).sub;
    devices
        .edit(|rows| {
            rows.extend([device("a", 6, 0), device("b", 7, 0)]);
            Ok(())
        })
        .unwrap();
    let mut counters = PairingCounters::default();
    counters.seed(devices.devices());
    assert_eq!(counters.observe(sub, 6), CounterObservation::Regressed);
    assert!(counters.is_current(sub, 7));
    assert!(!counters.is_current(sub, 6));
    assert_eq!(counters.observe(sub, 8), CounterObservation::Increased);
    assert!(!counters.is_current(sub, 7));
    assert!(!counters.is_current(Uuid::from_u128(43), 8));
}

/// The mark is saved on its own before acknowledgement, and a restart seeds from it.
#[test]
fn a_restart_or_a_repeated_old_value_never_revives_a_removed_phone() {
    let home = tempfile::tempdir().unwrap();
    let (a, b) = (device("a", 6, 0), device("b", 7, 0));
    let sub = b.sub;
    // Two rows at different counters can only coexist when written directly; R-405 never lowers the counter.
    let mut store = DeviceStore::new(home.path());
    paired(home.path(), std::slice::from_ref(&b));
    let confirmed = store.devices()[0].confirmation.clone();
    store
        .edit(|rows| {
            let mut old = device("a", 6, 0);
            old.confirmation = confirmed.clone();
            rows.push(old);
            Ok(())
        })
        .unwrap();
    let mut counters = PairingCounters::load(&mut store);
    assert!(counters.is_current(sub, 7));
    assert_eq!(
        store.observe_counter(&mut counters, sub, 8),
        CounterObservation::Increased
    );
    assert!(home.path().join("remote/pairing_marks.json").is_file());
    let mut restarted = DeviceStore::new(home.path());
    assert!(
        restarted.devices().is_empty(),
        "rows below the mark stay in devices.json"
    );
    let mut seeded = PairingCounters::load(&mut restarted);
    assert!(seeded.is_current(sub, 8), "the restart lost the saved mark");
    for old in [7, 6] {
        assert_eq!(
            restarted.observe_counter(&mut seeded, sub, old),
            CounterObservation::Regressed
        );
    }
    for row in [&a, &b] {
        assert!(
            restarted
                .paired_key(sub, &id_of(row), &seeded, &host())
                .is_none()
        );
    }
}

/// A second process that still holds the old mark in memory cannot use a removed phone.
#[test]
fn a_second_process_with_an_old_mark_cannot_use_a_removed_phone() {
    let home = tempfile::tempdir().unwrap();
    let b = device("b", 7, 0);
    let mut first = paired(home.path(), std::slice::from_ref(&b));
    let mut second = DeviceStore::new(home.path());
    let mut first_marks = PairingCounters::load(&mut first);
    let second_marks = PairingCounters::load(&mut second);
    assert!(
        second
            .paired_key(b.sub, &id_of(&b), &second_marks, &host())
            .is_some()
    );
    assert_eq!(
        first.observe_counter(&mut first_marks, b.sub, 8),
        CounterObservation::Increased
    );
    assert!(
        second
            .paired_key(b.sub, &id_of(&b), &second_marks, &host())
            .is_none()
    );
}

/// A host that cannot save the mark rejects the old phone but never acknowledges the unpair.
#[test]
fn a_read_only_host_never_claims_to_have_processed_an_unpair() {
    let home = tempfile::tempdir().unwrap();
    let b = device("b", 7, 0);
    let mut store = paired(home.path(), std::slice::from_ref(&b));
    let mut counters = PairingCounters::load(&mut store);
    super::store::WRITE_FAULT.set(Some(super::store::WriteFault::Rename));
    let observed = store.observe_counter(&mut counters, b.sub, 8);
    super::store::WRITE_FAULT.set(None);
    assert_eq!(observed, CounterObservation::Unsaved);
    assert!(!counters.is_current(b.sub, 7));
    assert!(
        store
            .paired_key(b.sub, &id_of(&b), &counters, &host())
            .is_none()
    );
    // The unsaved value is retried, and acknowledged once it is saved.
    assert_eq!(
        store.observe_counter(&mut counters, b.sub, 8),
        CounterObservation::Increased
    );
}

/// A row written into devices.json without the local typed-code confirmation is never usable.
#[test]
fn a_planted_device_row_is_not_usable() {
    let home = tempfile::tempdir().unwrap();
    let mut store = paired(home.path(), &[device("b", 7, 0)]);
    store
        .edit(|rows| {
            rows.push(device("p", 7, 0));
            let mut forged = device("q", 7, 0);
            forged.confirmation = rows[0].confirmation.clone();
            rows.push(forged);
            Ok(())
        })
        .unwrap();
    let counters = PairingCounters::load(&mut store);
    let sub = device("b", 7, 0).sub;
    assert!(
        store
            .paired_key(sub, &id_of(&device("b", 7, 0)), &counters, &host())
            .is_some()
    );
    for planted in ["p", "q"] {
        assert!(
            store
                .paired_key(sub, &id_of(&device(planted, 7, 0)), &counters, &host())
                .is_none(),
            "{planted}"
        );
    }
}

/// A pairing confirmed against an old in-memory mark is refused once another process saved a higher one.
#[test]
fn a_pairing_below_a_mark_saved_by_another_process_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let sub = device("a", 5, 0).sub;
    let first = DeviceStore::new(home.path());
    let mut first_marks = PairingCounters::default();
    assert_eq!(first_marks.observe(sub, 5), CounterObservation::Increased);
    let mut second = DeviceStore::new(home.path());
    let mut second_marks = PairingCounters::default();
    assert_eq!(
        second.observe_counter(&mut second_marks, sub, 6),
        CounterObservation::Increased
    );
    assert!(
        first
            .pair_confirmed(device("a", 5, 0), &first_marks, &host())
            .is_err()
    );
    assert!(second.devices().is_empty());
}

/// `remote status` and `remote devices` count and list only rows this machine's host key confirmed.
#[test]
fn only_confirmed_rows_are_shown() {
    let home = tempfile::tempdir().unwrap();
    let mut store = paired(home.path(), &[device("b", 7, 0)]);
    store
        .edit(|rows| {
            rows.push(device("p", 7, 0));
            Ok(())
        })
        .unwrap();
    assert_eq!(store.devices().len(), 2);
    let shown: Vec<_> = store
        .confirmed_devices(Some(&host()))
        .iter()
        .map(|device| device.device_id.clone())
        .collect();
    assert_eq!(shown, ["b"]);
    let other = super::super::keys::StaticKey::from_bytes([8; 32]);
    assert!(store.confirmed_devices(Some(&other)).is_empty());
    assert!(store.confirmed_devices(None).is_empty());
}

// --- Machines: peers.json, its own counter and the local choice (W-XPEER §§2.2, 2.4, 6). ---

use super::super::keys::PeerKey;

const PEER_SUB: Uuid = Uuid::from_u128(42);

fn machine(seed: u8, counter: u64) -> PeerRow {
    PeerRow {
        machine_id: [seed; 16],
        peer_static_public: PeerKey::from_bytes([seed; 32]).public(),
        pair_ref: [seed.wrapping_add(100); 16],
        label: format!("Laptop {seed}"),
        peer_pairing_counter: counter,
        paired_unix: 1,
        last_seen_unix: 1,
        deliver_without_asking: true,
        confirmation: String::new(),
    }
}

/// `machine(seed, counter)` as pair_confirmed writes it into this machine's file (choice off, confirmed).
fn confirmed_machine(seed: u8, counter: u64) -> PeerRow {
    let mut row = machine(seed, counter);
    row.deliver_without_asking = false;
    PeerFile {
        v: 1,
        sub: PEER_SUB,
        role: "peer".to_owned(),
        peer_static_private: *local_peer().private(),
        peers: Vec::new(),
    }
    .confirm(&host(), &mut row);
    row
}

fn local_peer() -> PeerKey {
    PeerKey::from_bytes([3; 32])
}

fn peer_counters(counter: u64) -> PeerCounters {
    let mut counters = PeerCounters::default();
    let _observation = counters.observe(PEER_SUB, counter);
    counters
}

fn peers_path(home: &Path) -> PathBuf {
    home.join(fuigo_config::REMOTE_PAIRING_DIR).join(PEERS)
}

#[test]
fn the_peer_store_has_the_exact_schema_and_never_touches_the_phone_store() {
    let home = tempfile::tempdir().unwrap();
    let store = PeerStore::new(home.path());
    store
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let remote = home.path().join(fuigo_config::REMOTE_PAIRING_DIR);
    assert!(
        !remote.join(DEVICES).exists(),
        "no machine row in devices.json"
    );
    assert!(DeviceStore::new(home.path()).devices().is_empty());
    let bytes = std::fs::read(peers_path(home.path())).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let keys = |v: &serde_json::Value| {
        let mut k: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(
        keys(&value),
        ["peer_static_private", "peers", "role", "sub", "v"]
    );
    assert_eq!(value["v"], 1);
    assert_eq!(value["role"], "peer");
    assert_eq!(value["sub"], PEER_SUB.hyphenated().to_string());
    assert_eq!(
        value["peer_static_private"],
        URL_SAFE.encode([3; 32]),
        "B[32] as canonical unpadded base64url"
    );
    let row = &value["peers"][0];
    assert_eq!(
        keys(row),
        [
            "confirmation",
            "deliver_without_asking",
            "label",
            "last_seen_unix",
            "machine_id",
            "pair_ref",
            "paired_unix",
            "peer_pairing_counter",
            "peer_static_public"
        ]
    );
    assert_eq!(row["peer_pairing_counter"], "7");
    assert_eq!(row["machine_id"], URL_SAFE.encode([1; 16]));
    assert_eq!(row["deliver_without_asking"], false, "a new row starts off");
    // The bytes round-trip exactly through the strict reader.
    assert_eq!(PeerFile::parse(&bytes).unwrap().to_bytes().unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&peers_path(home.path())), 0o600);
        assert_eq!(mode(&remote), 0o700);
    }
    let mut reader = PeerStore::new(home.path());
    let pins = reader.qualifying(PEER_SUB, &peer_counters(7), &host());
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].pair_ref, [101; 16]);
    assert_eq!(
        reader.local_key(PEER_SUB).unwrap().unwrap().public(),
        local_peer().public()
    );
    assert!(reader.local_key(Uuid::from_u128(43)).unwrap().is_none());
}

/// One malformation of a peer file.
type Change = dyn Fn(&mut serde_json::Value);

#[test]
fn a_phone_file_is_no_peer_store_and_a_peer_file_grants_no_phone() {
    let home = tempfile::tempdir().unwrap();
    let remote = home.path().join(fuigo_config::REMOTE_PAIRING_DIR);
    // A real phone and a real machine, then each file in the other's place.
    paired(home.path(), &[device("a", 7, 0)]);
    PeerStore::new(home.path())
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let phone_bytes = std::fs::read(remote.join(DEVICES)).unwrap();
    let peer_bytes = std::fs::read(peers_path(home.path())).unwrap();
    let mut counters = PairingCounters::default();
    let _observation = counters.observe(PEER_SUB, 7);
    assert_eq!(
        DeviceStore::new(home.path()).qualifying(PEER_SUB, &counters, &host()),
        1
    );
    assert_eq!(
        PeerStore::new(home.path())
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .len(),
        1
    );
    let put = |name: &str, bytes: &[u8]| {
        store::replace(&remote, name, |file| io::Write::write_all(file, bytes)).unwrap();
    };
    put(PEERS, &phone_bytes);
    put(DEVICES, &peer_bytes);
    assert!(
        PeerStore::new(home.path())
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .is_empty()
    );
    assert_eq!(
        DeviceStore::new(home.path()).qualifying(PEER_SUB, &counters, &host()),
        0
    );
    assert!(DeviceStore::new(home.path()).devices().is_empty());
    // Every malformed peer file means zero grants: role, version, extra or missing field, noncanonical counter,
    // duplicate machine, key or reference, padded bytes, a row with this machine's own key, empty.
    let mut good: serde_json::Value = serde_json::from_slice(&peer_bytes).unwrap();
    good["peers"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::to_value(confirmed_machine(2, 7)).unwrap());
    put(PEERS, &serde_json::to_vec(&good).unwrap());
    assert_eq!(
        PeerStore::new(home.path())
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .len(),
        2
    );
    let bad: Vec<Box<Change>> = vec![
        Box::new(|v: &mut serde_json::Value| v["role"] = "phone".into()),
        Box::new(|v: &mut serde_json::Value| v["v"] = 2.into()),
        Box::new(|v: &mut serde_json::Value| v["extra"] = 1.into()),
        Box::new(|v: &mut serde_json::Value| v["peers"][0]["push"] = serde_json::Value::Null),
        Box::new(|v: &mut serde_json::Value| {
            v["peers"][0]
                .as_object_mut()
                .unwrap()
                .remove("deliver_without_asking");
        }),
        Box::new(|v: &mut serde_json::Value| v["peers"][0]["peer_pairing_counter"] = "07".into()),
        Box::new(|v: &mut serde_json::Value| v["peers"][0]["peer_pairing_counter"] = 7.into()),
        Box::new(|v: &mut serde_json::Value| {
            v["peers"][1]["machine_id"] = v["peers"][0]["machine_id"].clone()
        }),
        Box::new(|v: &mut serde_json::Value| {
            v["peers"][1]["peer_static_public"] = v["peers"][0]["peer_static_public"].clone();
        }),
        Box::new(|v: &mut serde_json::Value| {
            v["peers"][1]["pair_ref"] = v["peers"][0]["pair_ref"].clone()
        }),
        Box::new(|v: &mut serde_json::Value| {
            v["peers"][0]["machine_id"] = format!("{}==", URL_SAFE.encode([1; 16])).into();
        }),
        Box::new(|v: &mut serde_json::Value| {
            v["peers"][0]["peer_static_public"] = URL_SAFE.encode(local_peer().public()).into();
        }),
        Box::new(|v: &mut serde_json::Value| v["peers"][0]["label"] = "".into()),
        Box::new(|v: &mut serde_json::Value| v["sub"] = "not-a-uuid".into()),
    ];
    for (i, change) in bad.iter().enumerate() {
        let mut v = good.clone();
        change(&mut v);
        put(PEERS, &serde_json::to_vec(&v).unwrap());
        assert!(
            PeerStore::new(home.path())
                .qualifying(PEER_SUB, &peer_counters(7), &host())
                .is_empty(),
            "case {i}"
        );
    }
    put(PEERS, b"");
    assert!(
        PeerStore::new(home.path())
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .is_empty()
    );
    // The phone store still works after all of it.
    put(DEVICES, &phone_bytes);
    assert_eq!(
        DeviceStore::new(home.path()).qualifying(PEER_SUB, &counters, &host()),
        1
    );
}

#[test]
fn the_machine_counter_is_independent_and_saved_before_it_is_acknowledged() {
    let home = tempfile::tempdir().unwrap();
    let remote = home.path().join(fuigo_config::REMOTE_PAIRING_DIR);
    paired(home.path(), &[device("a", 7, 0)]);
    let peers = PeerStore::new(home.path());
    peers
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let phone_bytes = std::fs::read(remote.join(DEVICES)).unwrap();
    let old_peers = std::fs::read(peers_path(home.path())).unwrap();
    let mut store = PeerStore::new(home.path());
    let mut counters = PeerCounters::load(&mut store, &host());
    assert!(counters.is_current(PEER_SUB, 7), "seeded from the rows");
    assert_eq!(
        store.observe_counter(&mut counters, PEER_SUB, 7),
        CounterObservation::Current
    );
    // Unpair all machines: the relay's larger value ends the machine and leaves the phone alone.
    assert_eq!(
        store.observe_counter(&mut counters, PEER_SUB, 1_700_000_000_000),
        CounterObservation::Increased
    );
    assert!(store.qualifying(PEER_SUB, &counters, &host()).is_empty());
    assert!(
        std::fs::read(peers_path(home.path())).unwrap() != old_peers,
        "pruned"
    );
    // The old file put back (a failed prune, a restore) stays unusable: the saved mark wins over its rows.
    store::replace(&remote, PEERS, |file| {
        io::Write::write_all(file, &old_peers)
    })
    .unwrap();
    assert!(
        store
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .is_empty(),
        "saved mark"
    );
    let mut reloaded = PeerCounters::load(&mut PeerStore::new(home.path()), &host());
    assert!(!reloaded.is_current(PEER_SUB, 7));
    assert!(store.qualifying(PEER_SUB, &reloaded, &host()).is_empty());
    assert_eq!(std::fs::read(remote.join(DEVICES)).unwrap(), phone_bytes);
    assert!(!remote.join(MARKS).exists(), "no phone mark written");
    let mut phone_counters = PairingCounters::default();
    let _observation = phone_counters.observe(PEER_SUB, 7);
    assert_eq!(
        DeviceStore::new(home.path()).qualifying(PEER_SUB, &phone_counters, &host()),
        1
    );
    // A restart, or a relay that says 7 again, never revives the machine.
    assert_eq!(
        store.observe_counter(&mut reloaded, PEER_SUB, 7),
        CounterObservation::Regressed
    );
    // Unpair all phones moves only the phone counter.
    let fresh = tempfile::tempdir().unwrap();
    paired(fresh.path(), &[device("a", 7, 0)]);
    PeerStore::new(fresh.path())
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let mut phones = DeviceStore::new(fresh.path());
    let mut phone_counters = PairingCounters::load(&mut phones);
    assert_eq!(
        phones.observe_counter(&mut phone_counters, PEER_SUB, 9),
        CounterObservation::Increased
    );
    assert!(phones.devices().is_empty());
    assert_eq!(
        PeerStore::new(fresh.path())
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .len(),
        1
    );
}

#[test]
fn the_choice_starts_off_and_changes_only_for_the_exact_shown_pin() {
    let home = tempfile::tempdir().unwrap();
    let store = PeerStore::new(home.path());
    let counters = peer_counters(7);
    store
        .pair_confirmed(machine(1, 7), PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    store
        .pair_confirmed(machine(2, 7), PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    let mut reader = PeerStore::new(home.path());
    let shown = reader.pin(PEER_SUB, &counters, &host(), &[1; 16]).unwrap();
    assert!(!shown.deliver_without_asking);
    // A stale or different pin changes nothing.
    for stale in [
        PeerPin {
            counter: 6,
            ..shown.clone()
        },
        PeerPin {
            pair_ref: [9; 16],
            ..shown.clone()
        },
        PeerPin {
            peer_static_public: [9; 32],
            ..shown.clone()
        },
    ] {
        assert!(
            store
                .set_choice(PEER_SUB, &stale, &counters, &host(), true)
                .is_err()
        );
    }
    assert!(
        store
            .set_choice(Uuid::from_u128(43), &shown, &counters, &host(), true)
            .is_err()
    );
    assert!(
        store
            .set_choice(PEER_SUB, &shown, &peer_counters(8), &host(), true)
            .is_err()
    );
    assert!(
        !reader
            .pin(PEER_SUB, &counters, &host(), &[1; 16])
            .unwrap()
            .deliver_without_asking
    );
    store
        .set_choice(PEER_SUB, &shown, &counters, &host(), true)
        .unwrap();
    assert!(
        reader
            .pin(PEER_SUB, &counters, &host(), &[1; 16])
            .unwrap()
            .deliver_without_asking
    );
    assert!(
        !reader
            .pin(PEER_SUB, &counters, &host(), &[2; 16])
            .unwrap()
            .deliver_without_asking,
        "only that machine"
    );
    // A last-seen update keeps it; re-pairing the same machine starts off again with a new reference.
    store.touch(shown.pair_ref, 50).unwrap();
    assert!(
        reader
            .pin(PEER_SUB, &counters, &host(), &[1; 16])
            .unwrap()
            .deliver_without_asking
    );
    let again = PeerRow {
        pair_ref: [77; 16],
        ..machine(1, 7)
    };
    store
        .pair_confirmed(again, PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    let repaired = reader.pin(PEER_SUB, &counters, &host(), &[1; 16]).unwrap();
    assert_eq!(repaired.pair_ref, [77; 16]);
    assert!(!repaired.deliver_without_asking);
    // Revoke removes the row and its choice; the other machine stays.
    store
        .set_choice(PEER_SUB, &repaired, &counters, &host(), true)
        .unwrap();
    store.revoke([77; 16]).unwrap();
    assert!(reader.pin(PEER_SUB, &counters, &host(), &[1; 16]).is_none());
    assert!(reader.pin(PEER_SUB, &counters, &host(), &[2; 16]).is_some());
    store.revoke_all().unwrap();
    assert!(reader.qualifying(PEER_SUB, &counters, &host()).is_empty());
    assert!(
        reader.local_key(PEER_SUB).unwrap().is_some(),
        "the key stays"
    );
    store.clear_subject().unwrap();
    assert!(
        !peers_path(home.path()).exists(),
        "the key goes with the subject"
    );
}

#[test]
fn enrollment_refuses_self_reuse_across_roles_and_conflicts() {
    let home = tempfile::tempdir().unwrap();
    let store = PeerStore::new(home.path());
    let counters = peer_counters(7);
    let pair =
        |row: PeerRow, key: &PeerKey| store.pair_confirmed(row, PEER_SUB, key, &counters, &host());
    let mut known = device("s", 7, 0);
    known.x25519_pub = PeerKey::from_bytes(*device_secret()).public();
    paired(home.path(), &[device("a", 7, 0), known]);
    let phone_key = device("a", 7, 0).x25519_pub;
    let own_machine = super::super::keys::key_id(&host().public());
    let refused = [
        PeerRow {
            machine_id: own_machine,
            ..machine(1, 7)
        },
        PeerRow {
            peer_static_public: local_peer().public(),
            ..machine(1, 7)
        },
        PeerRow {
            peer_static_public: host().public(),
            ..machine(1, 7)
        },
        PeerRow {
            peer_static_public: phone_key,
            ..machine(1, 7)
        },
        PeerRow {
            label: String::new(),
            ..machine(1, 7)
        },
        machine(1, 6),
    ];
    for (i, row) in refused.into_iter().enumerate() {
        assert!(pair(row, &local_peer()).is_err(), "case {i}");
    }
    assert!(!peers_path(home.path()).exists());
    // A local key equal to the host key or a phone's key is refused too.
    assert!(pair(machine(1, 7), &PeerKey::from_bytes([7; 32])).is_err());
    assert!(pair(machine(1, 7), &PeerKey::from_bytes(*device_secret())).is_err());
    pair(machine(1, 7), &local_peer()).unwrap();
    // The same machine with another key, another machine with its key, a used reference.
    assert!(
        pair(
            PeerRow {
                peer_static_public: [5; 32],
                ..machine(1, 7)
            },
            &local_peer()
        )
        .is_err()
    );
    assert!(
        pair(
            PeerRow {
                machine_id: [9; 16],
                ..machine(1, 7)
            },
            &local_peer()
        )
        .is_err()
    );
    assert!(
        pair(
            PeerRow {
                pair_ref: [101; 16],
                ..machine(2, 7)
            },
            &local_peer()
        )
        .is_err()
    );
    // A simultaneous first pairing that installed another key aborts; another account is refused.
    assert!(pair(machine(2, 7), &PeerKey::from_bytes([4; 32])).is_err());
    assert!(
        store
            .pair_confirmed(
                machine(2, 7),
                Uuid::from_u128(43),
                &local_peer(),
                &peer_counters(7),
                &host()
            )
            .is_err()
    );
    assert_eq!(
        PeerStore::new(home.path())
            .qualifying(PEER_SUB, &counters, &host())
            .len(),
        1
    );
    // The phone side refuses a machine's key as a phone, and sees the machine's account before a subject change.
    let mut phone = device("z", 7, 0);
    phone.x25519_pub = machine(1, 7).peer_static_public;
    let mut phone_counters = PairingCounters::default();
    let _observation = phone_counters.observe(PEER_SUB, 7);
    assert!(
        DeviceStore::new(home.path())
            .pair_confirmed(phone, &phone_counters, &host())
            .is_err()
    );
    let mut own = device("y", 7, 0);
    own.x25519_pub = local_peer().public();
    assert!(
        DeviceStore::new(home.path())
            .pair_confirmed(own, &phone_counters, &host())
            .is_err()
    );
    let other = tempfile::tempdir().unwrap();
    PeerStore::new(other.path())
        .pair_confirmed(machine(1, 7), PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    assert!(
        !DeviceStore::new(other.path())
            .has_other_subject(PEER_SUB)
            .unwrap()
    );
    assert!(
        DeviceStore::new(other.path())
            .has_other_subject(Uuid::from_u128(43))
            .unwrap()
    );
}

/// Rewrite peers.json as `change` says, bypassing every check (a planted or edited file).
fn edit_on_disk(home: &Path, change: impl FnOnce(&mut serde_json::Value)) {
    let path = peers_path(home);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    change(&mut value);
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
}

/// Only rows this machine's host key confirmed are paired. A planted row, a row whose choice (or any
/// other field but last seen) was changed on disk and a row copied from another machine's file are not paired, so
/// none can be delivered without asking.
#[test]
fn a_machine_row_without_this_hosts_confirmation_is_not_paired() {
    let home = tempfile::tempdir().unwrap();
    let store = PeerStore::new(home.path());
    let counters = peer_counters(7);
    store
        .pair_confirmed(machine(1, 7), PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    // A fresh reader each time: no cached revision can hide an edit on disk.
    let reader = || PeerStore::new(home.path());
    let shown = reader()
        .pin(PEER_SUB, &counters, &host(), &[1; 16])
        .unwrap();
    store
        .set_choice(PEER_SUB, &shown, &counters, &host(), true)
        .unwrap();
    let on = reader()
        .pin(PEER_SUB, &counters, &host(), &[1; 16])
        .unwrap();
    assert!(
        on.deliver_without_asking,
        "set_choice confirms what it writes"
    );
    // Another host key confirms nothing.
    let other_host = super::super::keys::StaticKey::from_bytes([8; 32]);
    assert!(
        reader()
            .qualifying(PEER_SUB, &counters, &other_host)
            .is_empty()
    );
    // Last seen is outside the confirmation.
    store.touch(shown.pair_ref, 99).unwrap();
    assert!(
        reader()
            .pin(PEER_SUB, &counters, &host(), &[1; 16])
            .is_some()
    );
    // A row from another machine's file (its own host key confirmed it there).
    let other = tempfile::tempdir().unwrap();
    PeerStore::new(other.path())
        .pair_confirmed(
            machine(5, 7),
            PEER_SUB,
            &local_peer(),
            &counters,
            &other_host,
        )
        .unwrap();
    let copied: serde_json::Value =
        serde_json::from_slice(&std::fs::read(peers_path(other.path())).unwrap()).unwrap();
    let copied = copied["peers"][0].clone();
    let planted = {
        let mut row = serde_json::to_value(machine(4, 7)).unwrap();
        row["confirmation"] = URL_SAFE.encode([0; 32]).into();
        row
    };
    edit_on_disk(home.path(), |file| {
        let rows = file["peers"].as_array_mut().unwrap();
        rows.push(copied);
        rows.push(planted);
    });
    let paired: Vec<_> = reader()
        .qualifying(PEER_SUB, &counters, &host())
        .iter()
        .map(|pin| pin.machine_id)
        .collect();
    assert_eq!(paired, [[1; 16]], "neither the copied nor the planted row");
    for machine_id in [[5; 16], [4; 16]] {
        assert!(
            reader()
                .pin(PEER_SUB, &counters, &host(), &machine_id)
                .is_none()
        );
    }
    // Each field the confirmation covers, changed on disk, unpairs the row; the choice first.
    let changes: Vec<Box<Change>> = vec![
        Box::new(|row: &mut serde_json::Value| row["deliver_without_asking"] = false.into()),
        Box::new(|row: &mut serde_json::Value| row["label"] = "Other".into()),
        Box::new(|row: &mut serde_json::Value| row["paired_unix"] = 2.into()),
        Box::new(|row: &mut serde_json::Value| row["pair_ref"] = URL_SAFE.encode([55; 16]).into()),
        Box::new(|row: &mut serde_json::Value| row["sub"] = serde_json::Value::Null),
    ];
    let good = std::fs::read(peers_path(home.path())).unwrap();
    for (i, change) in changes.iter().enumerate() {
        std::fs::write(peers_path(home.path()), &good).unwrap();
        if i == 4 {
            // The file's account: the same rows under another subject.
            edit_on_disk(home.path(), |file| {
                file["sub"] = Uuid::from_u128(43).hyphenated().to_string().into();
            });
            assert!(
                reader()
                    .qualifying(Uuid::from_u128(43), &peer_counters_for(43, 7), &host())
                    .is_empty(),
                "case {i}"
            );
            continue;
        }
        edit_on_disk(home.path(), |file| change(&mut file["peers"][0]));
        assert!(
            reader()
                .pin(PEER_SUB, &counters, &host(), &[1; 16])
                .is_none(),
            "case {i}"
        );
        let unconfirmed = PeerPin {
            deliver_without_asking: i != 0,
            ..shown.clone()
        };
        assert!(
            store
                .set_choice(PEER_SUB, &unconfirmed, &counters, &host(), true)
                .is_err(),
            "case {i}: a row that is not paired gets no choice"
        );
    }
}

fn peer_counters_for(sub: u128, counter: u64) -> PeerCounters {
    let mut counters = PeerCounters::default();
    let _observation = counters.observe(Uuid::from_u128(sub), counter);
    counters
}

/// A damaged peers.json is no paired machine and nothing else. It blocks neither sign-in nor phones nor
/// the acknowledgement of a new counter; pairing a machine names the damage; Unpair all machines and clear_subject
/// remove it unread (REVIEW-1 note 2, note 5).
#[test]
fn a_damaged_machine_store_blocks_nothing_and_unpair_all_removes_it_unread() {
    let home = tempfile::tempdir().unwrap();
    paired(home.path(), &[device("a", 7, 0)]);
    let damage = || std::fs::write(peers_path(home.path()), b"{\"v\":1,").unwrap();
    damage();
    let phones = DeviceStore::new(home.path());
    assert!(
        !phones.has_other_subject(PEER_SUB).unwrap(),
        "sign-in goes on"
    );
    let mut phone_counters = PairingCounters::default();
    let _observation = phone_counters.observe(PEER_SUB, 7);
    phones
        .pair_confirmed(device("b", 7, 0), &phone_counters, &host())
        .unwrap();
    let mut store = PeerStore::new(home.path());
    assert!(store.damaged());
    let mut counters = peer_counters(7);
    assert!(store.qualifying(PEER_SUB, &counters, &host()).is_empty());
    let refused = store
        .pair_confirmed(machine(1, 7), PEER_SUB, &local_peer(), &counters, &host())
        .unwrap_err();
    assert_eq!(refused.to_string(), DAMAGED_PEERS_MESSAGE);
    assert_eq!(
        store.observe_counter(&mut counters, PEER_SUB, 8),
        CounterObservation::Increased
    );
    assert!(peers_path(home.path()).exists(), "kept for Unpair all");
    store.revoke_all().unwrap();
    assert!(!peers_path(home.path()).exists());
    assert!(!store.damaged());
    store
        .pair_confirmed(machine(1, 8), PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    assert_eq!(store.qualifying(PEER_SUB, &counters, &host()).len(), 1);
    damage();
    store.clear_subject().unwrap();
    assert!(!peers_path(home.path()).exists());
}

/// REVIEW-1 note 3: after a crash between saving the mark and pruning, the dead row of the older counter blocks no
/// new pairing of that machine with a new key.
#[test]
fn a_dead_row_of_an_older_counter_never_blocks_a_new_pairing() {
    let home = tempfile::tempdir().unwrap();
    let store = PeerStore::new(home.path());
    store
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let remote = home.path().join(fuigo_config::REMOTE_PAIRING_DIR);
    save_marks_file(&remote, PEER_MARKS, PEER_SUB, 8).unwrap();
    let counters = peer_counters(8);
    let new_key = PeerRow {
        peer_static_public: [5; 32],
        pair_ref: [66; 16],
        ..machine(1, 8)
    };
    store
        .pair_confirmed(new_key, PEER_SUB, &local_peer(), &counters, &host())
        .unwrap();
    let pins = PeerStore::new(home.path()).qualifying(PEER_SUB, &counters, &host());
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].peer_static_public, [5; 32]);
}

/// REVIEW-1 note 4: a phone list that cannot be read refuses a machine pairing with a clear message, never as "no
/// phones".
#[test]
fn a_damaged_phone_store_refuses_a_machine_pairing() {
    let home = tempfile::tempdir().unwrap();
    paired(home.path(), &[device("a", 7, 0)]);
    let remote = home.path().join(fuigo_config::REMOTE_PAIRING_DIR);
    std::fs::write(remote.join(DEVICES), b"[{").unwrap();
    let refused = PeerStore::new(home.path())
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap_err();
    assert_eq!(refused.to_string(), DAMAGED_DEVICES_MESSAGE);
    assert!(!peers_path(home.path()).exists());
}

/// REVIEW-1 note 5: a machine mark that cannot be saved is never acknowledged, the old rows stop at once, and the
/// retry is acknowledged once the save works (the phone's WRITE_FAULT test for machines).
#[test]
fn an_unsaved_machine_mark_is_never_acknowledged_and_is_retried() {
    let home = tempfile::tempdir().unwrap();
    let mut store = PeerStore::new(home.path());
    store
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let mut counters = PeerCounters::load(&mut store, &host());
    assert_eq!(store.qualifying(PEER_SUB, &counters, &host()).len(), 1);
    super::store::WRITE_FAULT.set(Some(super::store::WriteFault::Rename));
    let observed = store.observe_counter(&mut counters, PEER_SUB, 8);
    super::store::WRITE_FAULT.set(None);
    assert_eq!(observed, CounterObservation::Unsaved);
    assert!(store.qualifying(PEER_SUB, &counters, &host()).is_empty());
    assert_eq!(
        store.observe_counter(&mut counters, PEER_SUB, 8),
        CounterObservation::Increased
    );
    assert!(
        read_marks_file(
            &home.path().join(fuigo_config::REMOTE_PAIRING_DIR),
            PEER_MARKS
        )
        .unwrap()
        .get(&PEER_SUB)
            == Some(&8)
    );
}

/// REVIEW-2 item 3: K is seeded only from rows this host key confirmed. A planted row with a higher counter does not
/// raise the mark, so the real pairing still qualifies.
#[test]
fn a_planted_row_never_raises_the_machine_counter() {
    let home = tempfile::tempdir().unwrap();
    PeerStore::new(home.path())
        .pair_confirmed(
            machine(1, 7),
            PEER_SUB,
            &local_peer(),
            &peer_counters(7),
            &host(),
        )
        .unwrap();
    let planted = {
        let mut row = serde_json::to_value(machine(4, 9)).unwrap();
        row["confirmation"] = URL_SAFE.encode([0; 32]).into();
        row
    };
    edit_on_disk(home.path(), |file| {
        file["peers"].as_array_mut().unwrap().push(planted)
    });
    let mut store = PeerStore::new(home.path());
    let counters = PeerCounters::load(&mut store, &host());
    assert!(
        counters.is_current(PEER_SUB, 7),
        "the planted 9 is not the mark"
    );
    let paired: Vec<_> = store
        .qualifying(PEER_SUB, &counters, &host())
        .iter()
        .map(|pin| pin.machine_id)
        .collect();
    assert_eq!(paired, [[1; 16]]);
}

/// A private key whose public half is paired as a phone in the enrollment test.
fn device_secret() -> &'static [u8; 32] {
    &[11; 32]
}

const URL_SAFE: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

/// For X1 5 (C1 K ruling): K is epoch-tagged (`RELAY_EPOCH << 44 | ms`, below 2^54), above 2^53 from epoch 512. Rows,
/// the saved mark and every comparison keep all 64 bits: 2^53 and 2^53 + 1 stay apart (an f64 would merge them).
#[test]
fn epoch_tagged_machine_counters_keep_every_bit() {
    for k in [
        (1u64 << 53) + 1,
        (1023 << 44) | 1_765_000_000_000,
        (1 << 54) - 1,
    ] {
        let home = tempfile::tempdir().unwrap();
        PeerStore::new(home.path())
            .pair_confirmed(
                machine(1, k),
                PEER_SUB,
                &local_peer(),
                &peer_counters(k),
                &host(),
            )
            .unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(peers_path(home.path())).unwrap()).unwrap();
        assert_eq!(value["peers"][0]["peer_pairing_counter"], k.to_string());
        let mut store = PeerStore::new(home.path());
        let mut counters = PeerCounters::load(&mut store, &host());
        assert!(counters.is_current(PEER_SUB, k), "{k}");
        assert!(!counters.is_current(PEER_SUB, k - 1), "{k}");
        assert_eq!(store.qualifying(PEER_SUB, &counters, &host()).len(), 1);
        assert_eq!(
            store.observe_counter(&mut counters, PEER_SUB, k - 1),
            CounterObservation::Regressed
        );
        assert_eq!(
            store.observe_counter(&mut counters, PEER_SUB, k),
            CounterObservation::Current
        );
        assert_eq!(
            store.observe_counter(&mut counters, PEER_SUB, k + 1),
            CounterObservation::Increased
        );
        assert!(store.qualifying(PEER_SUB, &counters, &host()).is_empty());
        let reloaded = PeerCounters::load(&mut PeerStore::new(home.path()), &host());
        assert!(reloaded.is_current(PEER_SUB, k + 1), "saved mark {k}");
        assert!(!reloaded.is_current(PEER_SUB, k), "saved mark {k}");
    }
}

/// A machine saved under a name with a bidi control (before new names were checked for one) still loads: the
/// check is on new names only, so an existing name never invalidates the peers file.
#[test]
fn a_stored_machine_name_with_a_bidi_control_still_loads() {
    let home = tempfile::tempdir().unwrap();
    let mut row = machine(1, 7);
    row.label = "Laptop \u{202E}1".to_owned();
    PeerStore::new(home.path())
        .pair_confirmed(row, PEER_SUB, &local_peer(), &peer_counters(7), &host())
        .unwrap();
    assert_eq!(
        PeerStore::new(home.path())
            .qualifying(PEER_SUB, &peer_counters(7), &host())
            .len(),
        1
    );
}

/// The pairing screen reads the list while another Fuigo rewrites it: it must never look empty.
#[cfg(unix)]
#[test]
fn a_list_replaced_while_it_is_read_is_still_read() {
    let home = tempfile::tempdir().unwrap();
    let root = paired(home.path(), &[device("a", 1, 1)]).root;
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for _ in 0..500 {
                store::replace(&root, DEVICES, |file| io::Write::write_all(file, b"{}")).unwrap();
            }
        });
        while !writer.is_finished() {
            store::read_file(&root, DEVICES).unwrap();
        }
    });
}
