#[cfg(windows)]
mod auto;
mod change;
mod copy;
#[cfg(windows)]
mod mount;
#[cfg(windows)]
mod watch;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
};

use apfs_core::{find_containers, Container, Volume};
use clap::{Args, Parser, Subcommand};
use vfs_core::{BlockDevice, Error, FileDevice, FileKind, FileSystem, Result};

/// Browse and copy files from APFS disks and images, and change what is on them.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Source {
    /// Disk image or raw device, e.g. \\.\PhysicalDrive1 or /dev/rdisk4
    disk: PathBuf,
    /// Volume name or its number from `info`; needed if there are several
    #[arg(long)]
    volume: Option<String>,
}

/// Where the commands that change something do so.
#[derive(Args)]
struct Target {
    #[command(flatten)]
    source: Source,
    /// Allow writing to a real disk (Windows only). EXPERIMENTAL: a bug could
    /// destroy everything on it, so use only disks without anything you need
    #[arg(long)]
    real_disk: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Show containers and volumes
    Info { disk: PathBuf },
    /// List a directory
    Ls {
        #[command(flatten)]
        source: Source,
        #[arg(default_value = "/")]
        path: String,
        /// Show permissions and size
        #[arg(short)]
        long: bool,
    },
    /// Write a file to standard output
    Cat {
        #[command(flatten)]
        source: Source,
        path: String,
    },
    /// Copy a file or directory tree to DEST, which must not exist yet
    Cp {
        #[command(flatten)]
        source: Source,
        path: String,
        dest: PathBuf,
    },
    /// Copy a local file or directory tree onto the volume, as PATH (experimental)
    Put {
        #[command(flatten)]
        target: Target,
        from: PathBuf,
        path: String,
    },
    /// Create a directory (experimental)
    Mkdir {
        #[command(flatten)]
        target: Target,
        path: String,
    },
    /// Delete a file or directory (experimental)
    Rm {
        #[command(flatten)]
        target: Target,
        path: String,
        /// Delete a directory with everything in it
        #[arg(short)]
        recursive: bool,
    },
    /// Rename or move a file or directory within the volume (experimental)
    Mv {
        #[command(flatten)]
        target: Target,
        path: String,
        new_path: String,
    },
    /// Find connected disks that contain APFS volumes (run as Administrator)
    #[cfg(windows)]
    Disks,
    /// Open APFS disks by themselves whenever they are plugged in (run as Administrator)
    #[cfg(windows)]
    Auto {
        #[command(subcommand)]
        action: auto::Auto,
    },
    /// Open a volume as a drive until Ctrl+C is pressed
    #[cfg(windows)]
    #[command(after_help = vfs_mount::WINFSP_NOTICE)]
    Mount {
        #[command(flatten)]
        target: Target,
        /// Drive letter, e.g. E: [default: first free letter from E:]
        drive: Option<String>,
        /// Allow changes too, not only reading (experimental); needs --real-disk for disks
        #[arg(long)]
        write: bool,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("apfs: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Returns false if some files could not be copied.
fn run(command: Command) -> Result<bool> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    match command {
        Command::Info { disk } => {
            let mut number = 0;
            for container in find_containers(Arc::new(FileDevice::open(disk)?))? {
                writeln!(out, "Container: {} MiB, {}-byte blocks", container.size() >> 20, container.block_size())?;
                for v in container.volumes()? {
                    let mut notes = vec![if v.case_sensitive { "case-sensitive" } else { "case-insensitive" }];
                    notes.extend(v.encrypted.then_some("encrypted"));
                    notes.extend(v.sealed.then_some("sealed"));
                    writeln!(
                        out,
                        "  [{number}] {}: {} MiB used, {} files, {} directories ({})",
                        v.name.escape_debug(),
                        v.used_bytes >> 20,
                        v.files,
                        v.directories,
                        notes.join(", ")
                    )?;
                    number += 1;
                }
            }
            if number == 0 {
                return Err(Error::Unsupported("no APFS volumes on this disk".into()));
            }
        }
        Command::Ls { source, path, long } => {
            let vol = open_volume(&source)?;
            let mut entries = vol.read_dir(vol.resolve(&path)?)?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for e in entries {
                if long {
                    let m = vol.metadata(e.id)?;
                    let kind = match m.kind {
                        FileKind::Directory => 'd',
                        FileKind::Symlink => 'l',
                        FileKind::File => '-',
                        FileKind::Other => '?',
                    };
                    write!(out, "{kind}{:04o} {:>12} ", m.mode, m.size)?;
                }
                // Escaped so a hostile name cannot send terminal control codes.
                write!(out, "{}", e.name.escape_debug())?;
                match e.kind {
                    FileKind::Directory => writeln!(out, "/")?,
                    FileKind::Symlink if long => writeln!(out, " -> {}", vol.read_link(e.id)?.escape_debug())?,
                    _ => writeln!(out)?,
                }
            }
        }
        Command::Cat { source, path } => {
            let vol = open_volume(&source)?;
            let file = vol.open(vol.resolve(&path)?)?;
            copy::stream(&*file, &mut out)?;
        }
        Command::Cp { source, path, dest } => {
            let vol = open_volume(&source)?;
            let report = copy::tree(&vol, vol.resolve(&path)?, &dest)?;
            for e in &report.errors {
                eprintln!("apfs: {e}");
            }
            writeln!(out, "{} files, {} MiB copied, {} errors", report.files, report.bytes >> 20, report.errors.len())?;
            out.flush()?;
            return Ok(report.errors.is_empty());
        }
        Command::Put { target, from, path } => {
            let report = change::put(&target, &from, &path)?;
            for e in &report.errors {
                eprintln!("apfs: {e}");
            }
            writeln!(out, "{} files, {} MiB copied, {} errors", report.files, report.bytes >> 20, report.errors.len())?;
            out.flush()?;
            return Ok(report.errors.is_empty());
        }
        Command::Mkdir { target, path } => change::mkdir(&target, &path)?,
        Command::Rm { target, path, recursive } => change::rm(&target, &path, recursive)?,
        Command::Mv { target, path, new_path } => change::mv(&target, &path, &new_path)?,
        #[cfg(windows)]
        Command::Disks => mount::disks(&mut out)?,
        #[cfg(windows)]
        Command::Auto { action } => {
            // The service prints from other threads for as long as it runs.
            drop(out);
            auto::run(action, &mut io::stdout())?;
            return Ok(true);
        }
        #[cfg(windows)]
        Command::Mount { target, drive, write } => mount::run(&target, drive, write)?,
    }
    out.flush()?;
    Ok(true)
}

fn open_volume(source: &Source) -> Result<Volume> {
    let (container, volume) = choose(source, Arc::new(FileDevice::open(&source.disk)?))?;
    container.open_volume(volume)
}

/// Finds the volume the user asked for: its container and its index in there.
fn choose(source: &Source, dev: Arc<dyn BlockDevice>) -> Result<(Arc<Container>, usize)> {
    let mut all = Vec::new();
    for container in find_containers(dev)? {
        let container = Arc::new(container);
        for info in container.volumes()? {
            all.push((container.clone(), info));
        }
    }
    let chosen = match &source.volume {
        Some(want) => all
            .iter()
            .position(|(_, v)| v.name == *want)
            .or_else(|| want.parse().ok().filter(|&n: &usize| n < all.len()))
            .ok_or_else(|| Error::Unsupported(format!("no volume called {want:?}; see `apfs info`")))?,
        None if all.len() == 1 => 0,
        None => {
            return Err(Error::Unsupported(format!(
                "{} APFS volumes on this disk; pick one with --volume (see `apfs info`)",
                all.len()
            )))
        }
    };
    let (container, info) = all.swap_remove(chosen);
    Ok((container, info.index))
}
