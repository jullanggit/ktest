// ## Speed of data movement
// Movement modes:
// - shrinking
// - evacuating
// - copying (from one fs to another)
//
// Metrics collected:
// - amount moved
// - time taken
//
// Modifiers
// - ongoing r/w (optional)
//
// ## Achieving shrink
// ### Single device
// Modes:
// - shrinking
// - new device + evacuate + remove old device
// - new fs + copy data
// ### Multi-device
// Modes:
// - shrinking
// - new device + evacuate + remove old device

use std::{
    env::args,
    fs::{self, File, create_dir, create_dir_all},
    io::{self, BufWriter, Read, Write},
    iter,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    str::FromStr,
    thread::sleep,
    time::{Duration, Instant},
};

use rand::{rng, seq::SliceRandom};

struct Dev {
    path: PathBuf,
    size_bytes: u64,
}

fn main() {
    let out_path = args().nth(1).unwrap();
    let mut devs = args()
        .skip(2)
        .map(|str| {
            let (path, human_size) = str.split_once('=').unwrap();
            Dev {
                path: path.into(),
                size_bytes: human_size_to_bytes(human_size),
            }
        })
        .collect::<Vec<_>>();
    devs.sort_unstable_by(|a, b| b.size_bytes.cmp(&a.size_bytes));

    // data_movement_single_dev(&devs, &out_path);
    data_movement_two_dev_nonuniform(&devs, &out_path);
}

fn data_movement_single_dev(devs: &[Dev], out_path: &str) {
    let biggest_dev_pair = [&devs[0], &devs[1]];
    let smaller_size = biggest_dev_pair[1].size_bytes;

    const STEPS: u64 = 10;
    const ITERS: usize = 5;
    let mut execs = (0..STEPS)
        .map(|i| (smaller_size - human_size_to_bytes("500M")) * i / (STEPS - 1)) // subtract from max size to avoid overfilling the fs
        .flat_map(|size| iter::repeat_n(size, ITERS))
        .collect::<Vec<_>>();
    execs.shuffle(&mut rng()); // try to spread external system load evenly across all sizes

    let prepared_data = format!("{out_path}/data");
    prepare_data(&prepared_data, smaller_size);

    let block_size = human_size_to_bytes("512k");
    let mut csv = "mode,moved_bytes,duration_ms\n".to_string();
    for data_written in execs.into_iter() {
        let mut shared = |mode: &str| {
            let primary_mount = if mode == "mv" { "/mnt/a" } else { "/mnt" };
            let secondary_mount = if mode == "mv" { "/mnt/b" } else { "/mnt" };

            // fmt & mount device a
            format_and_mount_bcachefs(
                &[(&biggest_dev_pair[0].path, None)],
                block_size,
                primary_mount,
            );

            write_data(
                data_written,
                &prepared_data,
                &format!("{primary_mount}/foo"),
                None,
            );

            // add device b
            if mode == "mv" {
                format_and_mount_bcachefs(
                    &[(&biggest_dev_pair[1].path, None)],
                    block_size,
                    "/mnt/b",
                );
            } else {
                add_device(&biggest_dev_pair[1].path, block_size)
            };

            let start = Instant::now();
            match mode {
                "shrink" => shrink_device(&biggest_dev_pair[0].path, 512 * block_size),
                "evacuate" => evacuate_device(&biggest_dev_pair[0].path),
                "mv" => {
                    let mut mv = Command::new("mv");
                    mv.arg("/mnt/a/foo").arg("/mnt/b/foo");
                    run_silent(&mut mv).unwrap();
                }
                _ => unreachable!(),
            }
            let duration = start.elapsed();

            let usage = device_usage(&biggest_dev_pair[1].path, secondary_mount);

            // unmount
            unmount(primary_mount);
            if mode == "mv" {
                unmount(secondary_mount);
            }

            let str = format!("{mode},{usage},{}\n", duration.as_millis());
            print!("{str}");
            csv.push_str(&str);
        };
        shared("mv");
        shared("evacuate");
        shared("shrink");
    }

    fs::write(format!("{out_path}/data-movement-single-dev.csv"), csv).unwrap();
}

/// Benchmarks data movement on a two-device setup with increasing varying amounts of data:
/// First dev a gets filled to half, then both dev a and b get filled equally until dev a is full, then dev b gets filled
fn data_movement_two_dev_nonuniform(devs: &[Dev], out_path: &str) {
    let [target_dev, secondary_dev, shrink_dev] = [&devs[0], &devs[1], &devs[2]];
    assert!(target_dev.size_bytes >= shrink_dev.size_bytes * 2);

    const STEPS: u64 = 10;
    const ITERS: usize = 5;
    let max_data = shrink_dev.size_bytes * 2 - human_size_to_bytes("2G"); // subtract from max size to avoid overfilling the fs
    let mut execs = (0..STEPS)
        .map(|i| max_data * i / (STEPS - 1))
        .flat_map(|size| iter::repeat_n(size, ITERS))
        .collect::<Vec<_>>();
    // execs.shuffle(&mut rng()); // try to spread external system load evenly across all sizes

    let prepared_data = format!("{out_path}/data");
    prepare_data(&prepared_data, max_data / 2);

    let block_size = human_size_to_bytes("512k");
    let mut csv = "mode,dev_a_bytes,dev_b_bytes,duration_ms\n".to_string();
    for data_written in execs.into_iter() {
        let mut shared = |mode: &str| {
            let primary_mount = if mode == "mv" { "/mnt/a" } else { "/mnt" };
            let secondary_mount = if mode == "mv" { "/mnt/b" } else { "/mnt" };

            // fmt & mount device a & b
            format_and_mount_bcachefs(
                &[
                    (&shrink_dev.path, Some(shrink_dev.size_bytes)),
                    (&secondary_dev.path, Some(shrink_dev.size_bytes)),
                ],
                block_size,
                primary_mount,
            );

            // write data
            let secondary_data = if data_written <= max_data / 4 {
                data_written
            } else if data_written <= max_data * 3 / 4 {
                max_data / 4 + (data_written - max_data / 4) / 2
            } else {
                max_data / 2
            };
            let primary_data = data_written - secondary_data;

            // println!(
            //     "{} + {}",
            //     bytes_to_human_size(secondary_data),
            //     bytes_to_human_size(primary_data)
            // );

            write_data(
                secondary_data,
                &prepared_data,
                &format!("{primary_mount}/foo"),
                Some(&secondary_dev.path),
            );
            write_data(
                primary_data,
                &prepared_data,
                &format!("{primary_mount}/bar"),
                Some(&shrink_dev.path),
            );

            sleep(Duration::from_secs(5)); // let fs usage reporting settle

            let secondary_usage = device_usage(&secondary_dev.path, primary_mount);
            let shrink_usage = device_usage(&shrink_dev.path, primary_mount);

            // add device c
            if mode == "mv" {
                format_and_mount_bcachefs(
                    &[(&target_dev.path, Some(shrink_dev.size_bytes * 2))],
                    block_size,
                    "/mnt/b",
                );
            } else {
                add_device(&target_dev.path, block_size)
            };

            let start = Instant::now();
            match mode {
                "shrink" => shrink_device(&shrink_dev.path, shrink_dev.size_bytes / 2),
                "evacuate" => evacuate_device(&shrink_dev.path),
                "mv" => {
                    fs::copy("/mnt/a/foo", "/mnt/b/foo").unwrap();
                    fs::copy("/mnt/a/bar", "/mnt/b/bar").unwrap();

                    fs::remove_file("/mnt/a/foo").unwrap();
                    fs::remove_file("/mnt/a/bar").unwrap();
                }
                _ => unreachable!(),
            }
            let duration = start.elapsed();

            // unmount
            unmount(primary_mount);
            if mode == "mv" {
                unmount(secondary_mount);
            }

            let str = format!(
                "{mode},{secondary_usage},{shrink_usage},{}\n",
                duration.as_millis()
            );
            print!("{str}");
            csv.push_str(&str);
        };
        shared("mv");
        shared("evacuate");
        shared("shrink");
    }

    fs::write(format!("{out_path}/data-movement.csv"), csv).unwrap();
}

/// Formats and mounts a bcachefs fs comprised of the given devices with their respective sizes at /mnt
fn format_and_mount_bcachefs(devs: &[(&Path, Option<u64>)], bucket_size: u64, mnt: &str) {
    create_dir_all(mnt).unwrap();
    let mut fmt = Command::new("bcachefs");
    fmt.arg("format")
        .arg("--force")
        .args(devs.iter().flat_map(|(path, fs_size)| {
            let mut base = fs_size
                .map(|fs_size| vec!["--fs_size".to_string(), fs_size.to_string()])
                .unwrap_or_default();
            base.append(&mut vec![
                "--bucket_size".to_string(),
                bucket_size.to_string(),
                "--label".into(),
                path_to_string(path),
                path_to_string(path),
            ]);

            base
        }));
    let joined_devices = devs
        .iter()
        .map(|(path, _)| *path)
        .map(path_to_string)
        .collect::<Vec<_>>()
        .join(":");
    let mut mount = Command::new("mount");
    mount.args(["-t", "bcachefs", &joined_devices, mnt]);

    run_silent(&mut fmt).unwrap();
    run_silent(&mut mount).unwrap();
}

fn unmount(mnt: &str) {
    let mut command = Command::new("umount");
    command.arg(mnt);
    run_silent(&mut command).unwrap();
}

fn add_device(path: &Path, bucket_size: u64) {
    let mut command = Command::new("bcachefs");
    command.args([
        "device".into(),
        "add".into(),
        "--force".into(),
        "/mnt".into(), // fs
        "--bucket_size".to_string(),
        bucket_size.to_string(),
        "--label".into(),
        path_to_string(path),
        path_to_string(path),
    ]);

    if let Err(output) = run_silent(&mut command) {
        // adding device succeeds despite this error
        assert!(
            String::from_utf8(output.stderr.clone())
                .unwrap()
                .contains("ioctl error: error marking new superblock: ENOSPC_disk_reservation"),
            "{output:#?}"
        )
    };
}

fn shrink_device(path: &Path, new_size: u64) {
    let mut command = Command::new("bcachefs");
    command.args([
        "device".into(),
        "resize".into(),
        "--shrink".into(),
        path_to_string(path),
        new_size.to_string(),
    ]);

    run_silent(&mut command).unwrap();
}

fn evacuate_device(path: &Path) {
    let mut command = Command::new("bcachefs");
    command.args(["device".into(), "evacuate".into(), path_to_string(path)]);

    run_silent(&mut command).unwrap();
}

/// Create a file containing at least `amount_bytes` of random data at `path`. Re-uses any existing file at `path` if it is big enough.
fn prepare_data(path: &str, amount_bytes: u64) {
    let mut file = File::options().write(true).create(true).open(path).unwrap();

    if file.metadata().unwrap().len() >= amount_bytes {
        return;
    }

    let mut buf = [0; 1024 * 1024]; // 1MiB

    let mut remaining = usize::try_from(amount_bytes).unwrap();
    while remaining > 0 {
        let n = remaining.min(buf.len());
        let start = Instant::now();
        fastrand::fill(&mut buf[..n]);
        file.write_all(&buf[..n]).unwrap();
        remaining -= n;
    }
}

/// Try to copy `amount_bytes` bytes from `source` to `path` and return success
fn write_data(amount_bytes: u64, source: &str, destination: &str, target: Option<&Path>) -> bool {
    let src = File::open(source).unwrap();
    let mut dst = File::create(destination).unwrap();

    if let Some(dev) = target {
        let mut command = Command::new("bcachefs");
        command.args([
            "set-file-option".into(),
            "--foreground_target".into(),
            path_to_string(dev),
            destination.into(),
        ]);

        run_silent(&mut command).unwrap();
    }

    let mut limited = src.take(amount_bytes);

    if let Err(e) = io::copy(&mut limited, &mut dst) {
        eprintln!("Error writing data: {e:#?}");
        return false;
    }

    true
}

fn device_usage(device: &Path, mnt: &str) -> u64 {
    let dev_str = path_to_string(device);
    assert!(dev_str.split_whitespace().count() == 1);

    let mut command = Command::new("bcachefs");
    command.args(["fs", "usage", mnt]);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:#?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .skip_while(|line| !line.starts_with("Device label"))
        .find(|line| line.contains(&dev_str))
        .and_then(|line| line.split_whitespace().nth(6))
        .and_then(|str| str.parse().ok())
        .unwrap()
}

/// Run command silently and return success
fn run_silent(command: &mut Command) -> Result<(), Output> {
    let output = command.output().unwrap();
    if output.status.success() {
        Ok(())
    } else {
        Err(output)
    }
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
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
