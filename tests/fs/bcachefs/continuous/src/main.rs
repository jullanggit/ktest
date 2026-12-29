// TODO
// - Replicas (on it)
// - Erasure coding
// - Device add / remove
// - All other fs options
// - Concurrent load
// - Changing (changeable) fs options mid-run & mid-shrink
// - Mixing per-file options

use std::{
    collections::HashMap,
    fmt::Display,
    fs::{self, File, remove_file},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    println,
    process::{Command, Stdio},
    thread::sleep,
    time::Duration,
    write,
};

use clap::{Parser, ValueEnum};
use log::{log_enabled, warn};
use rand::{Rng, SeedableRng, rngs::SmallRng, seq::SliceRandom, thread_rng};

use crate::alloc::max_data;

mod alloc;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Scratch devices available to the continuous test harness.
    #[arg(long = "device", required = true)]
    devices: Vec<String>,

    /// File to write the harness log to.
    #[arg(long)]
    log: PathBuf,

    /// Filesystem mountpoint managed by the wrapper.
    #[arg(long)]
    mountpoint: PathBuf,

    /// Number of operations to launch per case.
    #[arg(long, default_value_t = 20)]
    operations: usize,

    /// Deterministic seed for operation scheduling.
    #[arg(long)]
    seed: Option<u64>,

    /// Enable erasure coding
    #[arg(long, default_value_t = ErasureCoding::Random)]
    ec: ErasureCoding,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ErasureCoding {
    True,
    False,
    Random,
}
impl Display for ErasureCoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                ErasureCoding::True => "true",
                ErasureCoding::False => "false",
                ErasureCoding::Random => "random",
            }
        )
    }
}

fn main() {
    env_logger::init();

    let cli = Cli::parse();

    let seed = cli.seed.unwrap_or_else(|| thread_rng().r#gen());
    println!("Using seed: {seed}");
    let mut rng = SmallRng::seed_from_u64(seed);
    prepare_data(&mut rng);

    let fs_info = make_fs(&cli, &mut rng);
    mount_fs(&cli);
    run_operations(&cli, fs_info, &mut rng);
    fsck(&cli);
    unmount_fs(&cli);
}

const PREPARED_DATA_PATH: &str = "/tmp/random";
const PREPARED_DATA_AMOUNT: u64 = 1024 * 1024 * 1024; // 1 GB
fn prepare_data(rng: &mut SmallRng) {
    let mut file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(PREPARED_DATA_PATH)
        .unwrap();

    if file.metadata().unwrap().len() >= PREPARED_DATA_AMOUNT {
        return;
    }

    let mut buf = [0; 1024 * 1024]; // 1MiB

    let mut remaining = usize::try_from(PREPARED_DATA_AMOUNT).unwrap();
    while remaining > 0 {
        let n = remaining.min(buf.len());
        rng.fill(&mut buf[..n]);
        file.write_all(&buf[..n]).unwrap();
        remaining -= n;
    }
}

#[derive(Debug, Clone)]
struct FsInfo {
    device_infos: HashMap<String, DeviceInfo>,
    ec: bool,
    replicas: u8,
    btree_node_size: u64,
    gc_reserve_percent: u8,
}

#[derive(Debug, Clone)]
struct DeviceInfo {
    /// Size of the device in bytes.
    size: u64,
    fs_size: u64,
    /// Bucket size of the device in bytes.
    bucket_size: u64,
}

fn make_fs(cli: &Cli, rng: &mut SmallRng) -> FsInfo {
    let ec: bool = match cli.ec {
        ErasureCoding::True => true,
        ErasureCoding::False => false,
        ErasureCoding::Random => rng.r#gen(),
    };
    println!("ec = {ec}");

    let max_replicas = if ec {
        (cli.devices.len() - 1).min(3) // fault tolerance of ec replicas = normal replicas + 1
    } else {
        cli.devices.len()
    }
    .try_into()
    .unwrap();

    let replicas = rng.gen_range(1..=max_replicas);
    println!("replicas = {replicas}");

    let mut command = Command::new("bcachefs");
    command
        .arg("format")
        .arg("--force")
        .arg(format!("--replicas={replicas}"));
    if ec {
        command.arg("--erasure_code");
        for dev in &cli.devices {
            // force equal bucket sizes to make stripes be able to allocate across all devices.
            // TODO: allow different bucket sizes - would require more complicated capacity calculations
            command.arg("--bucket_size=512k").arg(dev);
        }
    } else {
        command.args(&cli.devices);
    }

    let output = command.output().unwrap();
    if !output.status.success() {
        panic!("{output:?}");
    }

    let format_output = String::from_utf8(output.stdout).unwrap();
    let btree_node_size = format_output
        .lines()
        .find_map(|line| line.trim().strip_prefix("btree_node_size:"))
        .map(human_size_to_bytes)
        .unwrap();
    let gc_reserve_percent = format_output
        .lines()
        .find_map(|line| line.trim().strip_prefix("gc_reserve_percent:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    FsInfo {
        ec,
        replicas,
        btree_node_size,
        gc_reserve_percent,
        device_infos: format_output
            .split("\nDevice ")
            .skip(2)
            .map(|str| {
                let (mut device, mut size, mut bucket_size) = ("", 0, 0);
                str.lines().for_each(|line| {
                    let (field, value) = line.split_once(':').unwrap();
                    match field.trim() {
                        "Size" => size = human_size_to_bytes(value),
                        "Bucket size" => bucket_size = human_size_to_bytes(value),
                        other if other.parse::<usize>().is_ok() => {
                            device = value.split_once('\t').unwrap().0.trim()
                        }
                        _ => {}
                    }
                });
                (
                    device.to_string(),
                    DeviceInfo {
                        size,
                        fs_size: size,
                        bucket_size,
                    },
                )
            })
            .collect(),
    }
}

fn human_size_to_bytes(size: &str) -> u64 {
    let size = size.trim();
    let (factor, trim) = match size.chars().last().unwrap() {
        'k' => (1024., true),
        'M' => (1024. * 1024., true),
        'G' => (1024. * 1024. * 1024., true),
        'T' => (1024. * 1024. * 1024. * 1024., true),
        _ => (1., false),
    };
    (size[..size.len() - if trim { 1 } else { 0 }]
        .parse::<f64>()
        .unwrap()
        * factor) as u64
}

fn bytes_to_human_size(size: u64) -> String {
    let mut size = size as f64;
    let mut unit = 'B';
    for u in ['k', 'M', 'G', 'T'] {
        if size < 1024. {
            break;
        }
        size /= 1024.;
        unit = u;
    }
    if size < 10. {
        format!("{:.2}{}", size, unit)
    } else if size < 100. {
        format!("{:.1}{}", size, unit)
    } else {
        format!("{:.0}{}", size, unit)
    }
}

fn mount_fs(cli: &Cli) {
    let mut command = Command::new("bcachefs");
    command
        .arg("mount")
        .arg(&cli.devices[0])
        .arg(&cli.mountpoint);

    assert!(command.spawn().unwrap().wait().unwrap().success());
}

fn run_operations(cli: &Cli, mut fs_info: FsInfo, rng: &mut SmallRng) {
    let min_bucket_size = fs_info
        .device_infos
        .values()
        .map(|info| info.bucket_size)
        .min()
        .unwrap();

    let mut files = Vec::new();

    let mut num_files = 0; // will be overwritten in first iteration
    for round in 0..cli.operations {
        let device = &cli.devices[rng.gen_range(0..cli.devices.len())];
        let device_size = fs_info.device_infos[device].size;

        let target_size = rng.gen_range(0..((1.08 * device_size as f64) as u64)); // TODO: actually use buckets here as that is the atomic space unit used

        let mut target_fs_info = fs_info.clone();
        target_fs_info.device_infos.get_mut(device).unwrap().fs_size = target_size;

        let max_data = max_data(&target_fs_info);

        // expensive operation
        if round % 10 == 0 {
            let max_num_files = (0.92 // don't over-fill fs so we don't run into any nondeterministic resizes
                * max_data as f64) as u64
                / min_bucket_size;

            num_files = if max_num_files == 0 {
                0
            } else {
                rng.gen_range(0..max_num_files)
            };
            make_num_files(num_files, min_bucket_size, &cli.mountpoint, &mut files, rng);
        };

        let usage = || {
            let mut command = Command::new("bcachefs");
            command
                .args(["fs", "usage", "-h", "--all"])
                .arg(&cli.mountpoint);

            String::from_utf8(command.output().unwrap().stdout).unwrap()
        };

        let (expected_outcome, reason) =
            if target_size < 512 * fs_info.device_infos[device].bucket_size {
                (false, "less than reserved space".into())
            } else if num_files * min_bucket_size > max_data {
                (
                    false,
                    format!(
                        "not enough space for data (oracle max: {})",
                        bytes_to_human_size(max_data)
                    ),
                )
            } else if target_size > device_size {
                (false, "bigger than device size".into())
            } else {
                (true, "no reason to fail".into())
            };

        println!(
            "{device} -> {} ({})",
            bytes_to_human_size(target_size),
            if expected_outcome {
                "success"
            } else {
                "failure"
            }
        );

        let usage_before = usage();

        let mut command = Command::new("bcachefs");
        command
            .args(["device", "resize", "--shrink", device])
            .arg(format!("{target_size}B"));

        let result = command.output().unwrap();
        if result.status.success() != expected_outcome {
            let usage_after = usage();
            warn!(
                "Unexpected outcome. Expected to {} because {}, but {}.\nResult: {result:?}\nUsage before: {usage_before}\nUsage after: {usage_after}",
                if expected_outcome { "succeed" } else { "fail" },
                reason,
                if result.status.success() {
                    "succeeded"
                } else {
                    "failed"
                }
            );
        }
        if result.status.success() {
            fs_info = target_fs_info;
        }

        wait_for_reconcile(&cli.mountpoint, min_bucket_size, rng);
    }
}

fn make_num_files(
    num_files: u64,
    file_size: u64,
    mountpoint: &Path,
    files: &mut Vec<u64>,
    rng: &mut SmallRng,
) {
    use std::cmp::Ordering::*;

    let file_path = |num: u64| {
        let mut path = mountpoint.to_path_buf();
        path.push(num.to_string());
        path
    };
    match (files.len() as u64).cmp(&num_files) {
        Less => {
            let diff = num_files - files.len() as u64;
            println!(
                "Add {} - total: {}",
                bytes_to_human_size(diff * file_size),
                bytes_to_human_size(num_files * file_size)
            );

            let next_num = files.iter().max().copied().unwrap_or(0) + 1;
            for num in next_num..(next_num + diff) {
                let file_path = file_path(num);

                write_random(&file_path, file_size, rng);

                files.push(num);
            }
        }
        Equal => {}
        Greater => {
            let diff = files.len() as u64 - num_files;
            println!(
                "Remove {} - total: {}",
                bytes_to_human_size(diff * file_size),
                bytes_to_human_size(num_files * file_size)
            );

            files.shuffle(rng);
            for file in files.drain(0..diff as usize) {
                remove_file(file_path(file)).unwrap();
            }
        }
    }
    wait_for_reconcile(mountpoint, file_size, rng);

    if log_enabled!(log::Level::Debug) {
        let mut command = Command::new("bcachefs");
        command.args(["fs", "usage", "-h", "--all"]).arg(mountpoint);

        let usage = String::from_utf8(command.output().unwrap().stdout).unwrap();
        println!("{usage}");
    }
}

fn write_random(path: &Path, amount: u64, rng: &mut SmallRng) {
    let mut src = File::open(PREPARED_DATA_PATH).unwrap();
    let mut dst = File::create(path).unwrap();

    let offset = rng.gen_range(0..PREPARED_DATA_AMOUNT - amount);
    src.seek(SeekFrom::Start(offset)).unwrap();
    let mut limited = src.take(amount);

    io::copy(&mut limited, &mut dst).unwrap();
}

/// wait for reconcile to finish
fn wait_for_reconcile(mountpoint: &Path, file_size: u64, rng: &mut SmallRng) {
    let mut wait = Command::new("bcachefs")
        .args(["reconcile", "wait"])
        .arg(mountpoint)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // at least 30s
    for _ in 0..600 {
        sleep(Duration::from_millis(50));
        if let Some(status) = wait.try_wait().unwrap() {
            assert!(status.success());
            return;
        } else {
            write_random(&mountpoint.join("reconcile-random"), file_size * 10, rng);
        }
    }
    panic!("timeout waiting for reconcile");
}

fn fsck(cli: &Cli) {
    let mut command = Command::new("bcachefs");
    command.arg("fsck").arg(&cli.mountpoint);

    assert!(command.spawn().unwrap().wait().unwrap().success());
}

fn unmount_fs(cli: &Cli) {
    let mut command = Command::new("umount");
    command.arg(&cli.mountpoint);

    assert!(command.spawn().unwrap().wait().unwrap().success());
}

// fn run_cmd(parts: &[&str]) {
//     let mut command = Command::new(parts[0]);
//     command.args(&parts[1..parts.len()]);

//     assert!(command.spawn().unwrap().wait().unwrap().success());
// }
