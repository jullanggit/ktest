/// TODO:
/// - handle/account for
///     - btree
///     - journal
///     - sb
///     - fragmentation
/// - find out why it goes into degraded sometimes
///     - maybe because of inaccurate oracle, maybe bug?
use std::collections::{HashMap, HashSet};

use log::debug;

use crate::{FsInfo, bytes_to_human_size, human_size_to_bytes};

/// Table of Predicted vs. Real, w/ shrink (so not from scratch -> suboptimal)
/// 2.84G vs 2.54G (ec=false, replicas=2)
/// 2.45G vs 2.38G (ec=false, replicas=1)
/// 1.75G vs 1.44G (ec=false, replicas=2)
/// 271M  vs 184M (ec=false, replicas=4)
pub fn max_data(fs_info: &FsInfo) -> u64 {
    let mut total_data = 0;

    let (mut per_device_reserved, mut raw_capacity) = (0, 0);
    let mut remaining_dev_capacities = fs_info
        .device_infos
        .iter()
        .map(|(dev, info)| {
            let nbuckets = info.fs_size / info.bucket_size;

            // fs/bcachefs_format.h
            const BTREE_MAX_DEPTH: u64 = 4;
            // fs/btree/interior_types.h
            const BTREE_RESERVE_MAX: u64 = 2 * BTREE_MAX_DEPTH - 1;
            const BTREE_NODE_RESERVE: u64 = 4 * BTREE_RESERVE_MAX;

            let btree_nodes_per_bucket = (info.bucket_size / fs_info.btree_node_size).max(1);

            // fs/init/dev.c
            let nr_btree_reserve = BTREE_NODE_RESERVE.div_ceil(btree_nodes_per_bucket);

            // fs/alloc/background.c
            let btree_reserve = nr_btree_reserve * 2;
            let copygc_reserve = nbuckets >> 6;
            let write_points = 3;

            let reserved_buckets = (btree_reserve + copygc_reserve + write_points) * 2;
            let usable_buckets = nbuckets.saturating_sub(reserved_buckets);

            per_device_reserved += reserved_buckets * info.bucket_size;
            raw_capacity += nbuckets * info.bucket_size;

            (dev.clone(), usable_buckets * info.bucket_size)
        })
        .collect::<HashMap<_, _>>();

    let gc_reserve = raw_capacity * fs_info.gc_reserve_percent as u64 / 100;
    let excess_reserve = gc_reserve.saturating_sub(per_device_reserved);

    println!(
        "remaining dev capacities: {:?}\ngc_reserve={} excess_reserve={}",
        &remaining_dev_capacities
            .iter()
            .map(|(key, value)| (key, bytes_to_human_size(*value)))
            .collect::<HashMap<_, _>>(),
        bytes_to_human_size(gc_reserve),
        bytes_to_human_size(excess_reserve),
    );

    let mut debug_allocs = HashMap::new();

    let mut ec_failed = false;
    loop {
        let allocated = if fs_info.ec && !ec_failed {
            if let Some(allocated) = try_alloc_ec(
                fs_info,
                &mut remaining_dev_capacities,
                excess_reserve,
                &mut debug_allocs,
            ) {
                Some(allocated)
            } else {
                ec_failed = true;
                continue;
            }
        } else {
            try_alloc(
                fs_info,
                &mut remaining_dev_capacities,
                excess_reserve,
                &mut debug_allocs,
            )
        };

        if let Some(allocated) = allocated {
            total_data += allocated;
        } else {
            break;
        }
    }

    println!(
        "remaining dev capacities: {:?}\nallocs: {:?}\ntotal_data={}",
        &remaining_dev_capacities
            .iter()
            .map(|(key, value)| (key, bytes_to_human_size(*value)))
            .collect::<HashMap<_, _>>(),
        debug_allocs
            .iter()
            .map(|(key, value)| (key, bytes_to_human_size(*value)))
            .collect::<HashMap<_, _>>(),
        bytes_to_human_size(total_data),
    );

    total_data
}

fn try_alloc_ec(
    fs_info: &FsInfo,
    remaining_dev_capacities: &mut HashMap<String, u64>,
    global_reserve: u64,
    debug_allocs: &mut HashMap<Vec<String>, u64>,
) -> Option<u64> {
    assert!(fs_info.ec);

    let mut bucket_sizes = HashMap::<_, u8>::new();
    for dev_info in fs_info.device_infos.values() {
        *bucket_sizes.entry(dev_info.bucket_size).or_default() += 1;
    }
    let majority_bucket_size = *bucket_sizes.iter().max_by_key(|&(_, num)| num).unwrap().0;

    let mut majority_devices = fs_info
        .device_infos
        .iter()
        .filter(|(_, dev_info)| dev_info.bucket_size == majority_bucket_size)
        .map(|(dev, _)| dev)
        .collect::<Vec<_>>();
    assert!(
        majority_devices.len() <= 16,
        "stripe width > 16 not yet accounted for"
    );

    majority_devices.sort();

    let any_dev_not_enough_capacity = majority_devices
        .iter()
        .any(|dev| *remaining_dev_capacities.get(*dev).unwrap() < majority_bucket_size);
    let reserve_reached = (remaining_dev_capacities.values().copied().sum::<u64>()
        - majority_devices.len() as u64 * majority_bucket_size
        < global_reserve);
    if any_dev_not_enough_capacity || reserve_reached {
        return None;
    }

    let num_data_stripes = majority_devices.len() as u64 - (fs_info.replicas - 1) as u64;
    for dev in &majority_devices {
        *remaining_dev_capacities.get_mut(dev.clone()).unwrap() -= majority_bucket_size;
    }

    *debug_allocs
        .entry(majority_devices.into_iter().cloned().collect())
        .or_default() += majority_bucket_size;

    Some(majority_bucket_size * num_data_stripes)
}

fn try_alloc(
    fs_info: &FsInfo,
    remaining_dev_capacities: &mut HashMap<String, u64>,
    global_reserve: u64,
    debug_allocs: &mut HashMap<Vec<String>, u64>,
) -> Option<u64> {
    let chosen_devices = {
        let mut vec = remaining_dev_capacities.iter().collect::<Vec<_>>();
        vec.sort_by_key(|&(_, remaining_capacity)| remaining_capacity);
        vec.reverse();

        let mut out = vec
            .into_iter()
            .take(fs_info.replicas as usize)
            .map(|(dev, _)| dev.clone())
            .collect::<Vec<_>>();
        out.sort();
        out
    };

    let min_bucket_size = chosen_devices
        .iter()
        .map(|dev| fs_info.device_infos[dev].bucket_size)
        .min()
        .unwrap();

    let any_dev_not_enough_capacity = chosen_devices
        .iter()
        .any(|dev| *remaining_dev_capacities.get(dev).unwrap() < min_bucket_size);
    let reserve_reached = (remaining_dev_capacities
        .values()
        .copied()
        .sum::<u64>()
        .saturating_sub(chosen_devices.len() as u64 * min_bucket_size)
        < global_reserve);
    if any_dev_not_enough_capacity || reserve_reached {
        return None;
    }

    for dev in &chosen_devices {
        *remaining_dev_capacities.get_mut(dev).unwrap() -= min_bucket_size;
    }

    *debug_allocs.entry(chosen_devices).or_default() += min_bucket_size;

    Some(min_bucket_size)
}

#[cfg(test)]
mod test {
    use crate::{DeviceInfo, FsInfo, alloc::max_data, human_size_to_bytes};

    #[test]
    fn trivial_capacity() {
        let fs_info = FsInfo {
            device_infos: vec![(
                "a".into(),
                DeviceInfo {
                    size: 1024_u64.pow(3),
                    fs_size: 1024_u64.pow(3),
                    bucket_size: 512 * 1024,
                },
            )]
            .into_iter()
            .collect(),
            ec: false,
            replicas: 1,
            btree_node_size: 256 * 1024,
            gc_reserve_percent: 8,
        };

        let max_data = max_data(&fs_info);
        assert!(
            (940 * 1024u64.pow(2)..950 * 1024u64.pow(2)).contains(&max_data),
            "{max_data}"
        );
    }

    fn dev(name: &str, size: &str, fs_size: &str, bucket_size: &str) -> (String, DeviceInfo) {
        (
            name.to_string(),
            DeviceInfo {
                size: human_size_to_bytes(size),
                fs_size: human_size_to_bytes(fs_size),
                bucket_size: human_size_to_bytes(bucket_size),
            },
        )
    }

    #[test]
    fn remove_me_debug() {
        let fs_info = FsInfo {
            device_infos: vec![
                dev("vdb", "3G", "714M", "1M"),
                dev("vdc", "2G", "746M", "1M"),
                dev("vdd", "1G", "311M", "512k"),
                dev("vde", "1G", "369M", "512k"),
            ]
            .into_iter()
            .collect(),
            ec: false,
            replicas: 4,
            btree_node_size: human_size_to_bytes("256k"),
            gc_reserve_percent: 8,
        };

        let max_data = max_data(&fs_info);
        panic!("{}", crate::bytes_to_human_size(max_data));
    }
}
