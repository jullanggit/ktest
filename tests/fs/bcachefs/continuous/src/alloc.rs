use std::collections::HashMap;

use crate::FsInfo;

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

    let mut ec_failed = false;
    loop {
        let allocated = if fs_info.ec && !ec_failed {
            if let Some(allocated) = try_alloc_ec(fs_info, &mut remaining_dev_capacities) {
                Some(allocated)
            } else {
                ec_failed = true;
                continue;
            }
        } else {
            try_alloc(fs_info, &mut remaining_dev_capacities)
        };

        if let Some(allocated) = allocated {
            total_data += allocated;
        } else {
            break;
        }
    }

    let gc_reserve = raw_capacity * fs_info.gc_reserve_percent as u64 / 100;
    let excess_reserve = gc_reserve.saturating_sub(per_device_reserved);

    total_data.saturating_sub(excess_reserve)
}

fn try_alloc_ec(
    fs_info: &FsInfo,
    remaining_dev_capacities: &mut HashMap<String, u64>,
) -> Option<u64> {
    assert!(fs_info.ec);

    let mut bucket_sizes = HashMap::<_, u8>::new();
    for dev_info in fs_info.device_infos.values() {
        *bucket_sizes.entry(dev_info.bucket_size).or_default() += 1;
    }
    let majority_bucket_size = *bucket_sizes.iter().max_by_key(|(_, &num)| num).unwrap().0;

    let majority_devices = fs_info
        .device_infos
        .iter()
        .filter(|(_, dev_info)| dev_info.bucket_size == majority_bucket_size)
        .map(|(dev, _)| dev)
        .collect::<Vec<_>>();
    assert!(
        majority_devices.len() <= 16,
        "stripe width > 16 not yet accounted for"
    );

    if majority_devices
        .iter()
        .any(|dev| *remaining_dev_capacities.get(*dev).unwrap() < majority_bucket_size)
    {
        return None;
    }

    let num_data_stripes = majority_devices.len() as u64 - (fs_info.replicas - 1) as u64;
    for dev in majority_devices {
        *remaining_dev_capacities.get_mut(dev).unwrap() -= majority_bucket_size;
    }

    Some(majority_bucket_size * num_data_stripes)
}

fn try_alloc(fs_info: &FsInfo, remaining_dev_capacities: &mut HashMap<String, u64>) -> Option<u64> {
    let chosen_devices = {
        let mut vec = remaining_dev_capacities.iter().collect::<Vec<_>>();
        vec.sort_by_key(|(_, &remaining_capacity)| remaining_capacity);
        vec.reverse();

        vec.into_iter()
            .take(fs_info.replicas as usize)
            .map(|(dev, _)| dev.clone())
            .collect::<Vec<_>>()
    };

    let min_bucket_size = chosen_devices
        .iter()
        .map(|dev| fs_info.device_infos[dev].bucket_size)
        .min()
        .unwrap();

    for dev in chosen_devices {
        let remaining_capacity = remaining_dev_capacities.get_mut(&dev).unwrap();
        *remaining_capacity = remaining_capacity.checked_sub(min_bucket_size)?;
    }

    Some(min_bucket_size)
}

#[cfg(test)]
mod test {
    use crate::{alloc::max_data, DeviceInfo, FsInfo};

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
}
