//! cargo run --release -p privchat-internal --example registry_lookup
//! Lookup only. Neither the router lock nor handler execution is timed.
use privchat_internal::gate_routes::{slot_by_id, slot_by_path, HANDLER_METHODS as METHODS};
use std::{collections::HashMap, hint::black_box, time::Instant};

fn measure(
    keys: &[(&str, u16)],
    lookup: impl Fn(&str, u16) -> Option<usize> + Sync,
    readers: usize,
) -> f64 {
    let mut samples = [0.0; 7];
    for sample in &mut samples {
        let start = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..readers {
                scope.spawn(|| {
                    for _ in 0..1024 {
                        for &(key, id) in keys {
                            black_box(lookup(black_box(key), black_box(id)));
                        }
                    }
                });
            }
        });
        *sample = start.elapsed().as_nanos() as f64 / (readers * 1024 * keys.len()) as f64;
    }
    samples.sort_by(f64::total_cmp);
    samples[3]
}

fn main() {
    let map: HashMap<_, _> = METHODS
        .iter()
        .enumerate()
        .map(|(i, m)| (m.path(), i))
        .collect();
    let keys: Vec<_> = METHODS.iter().map(|m| (m.path(), m.id())).collect();
    let hot = vec![
        (
            "sync/submit",
            privchat_internal::gate_routes::methods::SYNC_SUBMIT.id()
        );
        keys.len()
    ];
    let misses = vec![("sync/submiT", u16::MAX); keys.len()];
    let unknown: Vec<_> = METHODS
        .iter()
        .map(|m| {
            let mut path = m.path().to_owned();
            path.pop();
            path.push('!');
            path
        })
        .collect();
    let varied: Vec<_> = unknown
        .iter()
        .zip(METHODS)
        .map(|(s, m)| (s.as_str(), m.id()))
        .collect();
    let by_id = |key: &str, id| slot_by_id(id).filter(|&i| METHODS[i].path() == key);
    for readers in [1, 4] {
        for (label, set) in [
            ("all", &keys),
            ("hot", &hot),
            ("miss", &misses),
            ("mismatch", &varied),
        ] {
            for &(key, id) in set {
                assert_eq!(map.get(key).copied(), slot_by_path(key));
                assert_eq!(slot_by_path(key), by_id(key, id));
            }
            let hash = measure(set, |k, _| map.get(k).copied(), readers);
            let path = measure(set, |k, _| slot_by_path(k), readers);
            let id = measure(set, by_id, readers);
            println!("methods={} readers={readers} {label} median wall ns/lookup hash={hash:.2} path={path:.2} id+path={id:.2}",METHODS.len());
        }
    }
}
